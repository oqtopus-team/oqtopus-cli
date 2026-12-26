//! Safe extraction of GitHub source archives with their top-level directory removed.
//!
//! Every entry of an archive is validated before anything is written, and the links of a relocated
//! subtree can be revalidated after the fact. Failures are returned as data ([`ExtractError`],
//! [`DirectoryLinksError`]); callers decide how to word them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Cursor};
use std::path::{Component as PathComponent, Path, PathBuf};

use flate2::read::GzDecoder;

/// Links followed while resolving one symbolic link before it is treated as a cycle.
const MAX_FOLLOWED_LINKS: usize = 40;

/// A failure to extract a GitHub source archive.
///
/// Entry paths are relative to the extraction directory, after the top-level directory is removed,
/// except in [`ExtractError::UnsafeEntryPath`], which keeps the path as the archive names it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ExtractError {
    /// The archive could not be decompressed, or an entry header could not be read.
    #[error("failed to read archive")]
    ReadArchive {
        #[source]
        cause: io::Error,
    },
    /// An entry path does not start with a plain top-level directory name, or is absolute or
    /// contains `..` once that directory is removed.
    #[error("unsafe archive entry path '{}'", path.display())]
    UnsafeEntryPath { path: PathBuf },
    /// Two entries name the same path.
    #[error("duplicate archive entry '{}'", path.display())]
    DuplicateEntry { path: PathBuf },
    /// An entry is neither a directory, a regular file, nor a symbolic link.
    #[error("unsupported archive entry type {entry_type:?} for '{}'", path.display())]
    UnsupportedEntryType {
        path: PathBuf,
        entry_type: tar::EntryType,
    },
    /// A symbolic link entry has no target.
    #[error("symbolic link '{}' has no target", path.display())]
    MissingLinkTarget { path: PathBuf },
    /// An entry would be written through a symbolic link of the same archive.
    #[error("archive entry '{}' is inside symbolic link '{}'", path.display(), symlink.display())]
    EntryThroughSymlink { path: PathBuf, symlink: PathBuf },
    /// A symbolic link entry resolves outside the extracted tree.
    #[error("unsafe symbolic link '{}'", path.display())]
    UnsafeSymlink {
        path: PathBuf,
        link: PathBuf,
        #[source]
        cause: LinkTargetError,
    },
    /// The extraction directory, or a path an entry would be written through, is already a
    /// symbolic link.
    #[error("'{}' is an existing symbolic link", path.display())]
    ExistingSymlink { path: PathBuf },
    /// The extraction directory could not be created.
    #[error("failed to create '{}'", path.display())]
    CreateTarget {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// An entry could not be written to its destination.
    #[error("failed to unpack '{}'", path.display())]
    Unpack {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
}

/// A failure to validate the symbolic links of a directory tree.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DirectoryLinksError {
    /// A directory of the tree could not be listed.
    #[error("failed to read directory '{}'", path.display())]
    ReadDirectory {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The type of an entry could not be determined.
    #[error("failed to read the file type of '{}'", path.display())]
    FileType {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// The target of a symbolic link could not be read.
    #[error("failed to read symbolic link '{}'", path.display())]
    ReadLink {
        path: PathBuf,
        #[source]
        cause: io::Error,
    },
    /// A symbolic link resolves outside the tree. `path` is relative to the validated root.
    #[error("unsafe symbolic link '{}'", path.display())]
    UnsafeSymlink {
        path: PathBuf,
        link: PathBuf,
        #[source]
        cause: LinkTargetError,
    },
}

/// Why a symbolic link target is not confined to the tree that contains the link.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LinkTargetError {
    #[error("the target is an absolute path")]
    Absolute,
    #[error("the target leaves the tree")]
    Escapes,
    #[error("too many levels of symbolic links")]
    TooManyLinks,
}

pub(crate) fn extract_github_archive(bytes: &[u8], target: &Path) -> Result<(), ExtractError> {
    inspect_archive(bytes)?;
    if is_symlink(target) {
        return Err(ExtractError::ExistingSymlink {
            path: target.to_owned(),
        });
    }
    fs::create_dir_all(target).map_err(|cause| ExtractError::CreateTarget {
        path: target.to_owned(),
        cause,
    })?;
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(read_archive)?;

    for entry in entries {
        let mut entry = entry.map_err(read_archive)?;
        let path = entry.path().map_err(read_archive)?;
        let relative = stripped_path(&path)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        ensure_no_existing_symlink(target, &relative)?;
        let destination = target.join(relative);
        entry
            .unpack(&destination)
            .map_err(|cause| ExtractError::Unpack {
                path: destination,
                cause,
            })?;
    }
    Ok(())
}

fn read_archive(cause: io::Error) -> ExtractError {
    ExtractError::ReadArchive { cause }
}

/// Validates the complete entry graph before creating anything.
///
/// A safe symlink may point elsewhere inside the extracted tree, but no archive entry may use a
/// symlink as its parent. This keeps extraction from writing through links; target validation
/// separately resolves the complete link graph to catch escapes through chains and pivots.
fn inspect_archive(bytes: &[u8]) -> Result<(), ExtractError> {
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(read_archive)?;
    let mut paths = Vec::new();
    let mut symlinks = HashMap::new();
    let mut seen = HashSet::new();

    for entry in entries {
        let entry = entry.map_err(read_archive)?;
        let path = entry.path().map_err(read_archive)?;
        let relative = stripped_path(&path)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        if !seen.insert(relative.clone()) {
            return Err(ExtractError::DuplicateEntry { path: relative });
        }

        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() {
            let link = entry.link_name().map_err(read_archive)?.ok_or_else(|| {
                ExtractError::MissingLinkTarget {
                    path: relative.clone(),
                }
            })?;
            symlinks.insert(relative.clone(), link.into_owned());
        } else if !entry_type.is_dir() && !entry_type.is_file() {
            // This includes hard links: extracting one requires resolving another archive path and
            // is unnecessary for GitHub source archives, so it is rejected instead of risking an
            // unchecked destination.
            return Err(ExtractError::UnsupportedEntryType {
                path: relative,
                entry_type,
            });
        }
        paths.push(relative);
    }

    for path in &paths {
        if let Some(symlink) = symlinks
            .keys()
            .find(|symlink| path != *symlink && path.starts_with(symlink))
        {
            return Err(ExtractError::EntryThroughSymlink {
                path: path.clone(),
                symlink: symlink.clone(),
            });
        }
    }
    for (path, link) in &symlinks {
        validate_symlink_target(path, link, &symlinks).map_err(|cause| {
            ExtractError::UnsafeSymlink {
                path: path.clone(),
                link: link.clone(),
                cause,
            }
        })?;
    }
    Ok(())
}

/// Removes the single top-level directory that GitHub wraps every source archive in.
///
/// Leading `.` components are not a directory and are skipped first, so `./repo-sha/file` becomes
/// `file`. The removed component must then be a plain name: an entry that starts with a root,
/// a prefix, or `..` is rejected rather than having that component dropped. The remaining path
/// must be relative and free of `..`, so a malicious entry cannot name a destination outside the
/// extraction directory. An entry with nothing left, such as the top-level directory itself or
/// `./`, yields an empty path and is skipped by the callers.
fn stripped_path(path: &Path) -> Result<PathBuf, ExtractError> {
    let unsafe_path = || ExtractError::UnsafeEntryPath {
        path: path.to_owned(),
    };
    let mut components = path
        .components()
        .skip_while(|component| matches!(component, PathComponent::CurDir));
    match components.next() {
        Some(PathComponent::Normal(_)) | None => {}
        Some(_) => return Err(unsafe_path()),
    }
    let relative = components.collect::<PathBuf>();
    if relative
        .components()
        .any(|component| !matches!(component, PathComponent::Normal(_) | PathComponent::CurDir))
    {
        return Err(unsafe_path());
    }
    Ok(relative)
}

/// Resolves links before applying `..`, matching filesystem traversal rather than lexical depth.
///
/// `path` and the keys of `symlinks` are relative to the root of the tree; a target must resolve
/// to a path inside it.
fn validate_symlink_target(
    path: &Path,
    link: &Path,
    symlinks: &HashMap<PathBuf, PathBuf>,
) -> Result<(), LinkTargetError> {
    let mut resolved = path.parent().unwrap_or_else(|| Path::new("")).to_owned();
    let mut pending = link.components().collect::<VecDeque<_>>();
    let mut followed = 0;
    while let Some(component) = pending.pop_front() {
        match component {
            PathComponent::Normal(part) => {
                resolved.push(part);
                if let Some(target) = symlinks.get(&resolved) {
                    followed += 1;
                    if followed > MAX_FOLLOWED_LINKS {
                        return Err(LinkTargetError::TooManyLinks);
                    }
                    resolved.pop();
                    for component in target.components().rev() {
                        pending.push_front(component);
                    }
                }
            }
            PathComponent::CurDir => {}
            PathComponent::ParentDir => {
                if !resolved.pop() {
                    return Err(LinkTargetError::Escapes);
                }
            }
            PathComponent::RootDir | PathComponent::Prefix(_) => {
                return Err(LinkTargetError::Absolute);
            }
        }
    }
    Ok(())
}

/// Revalidates a subtree before relocation: links must stay inside the copied template itself.
pub(crate) fn validate_directory_symlinks(root: &Path) -> Result<(), DirectoryLinksError> {
    // Each directory is paired with its path relative to `root`, the form link resolution uses.
    let mut pending = vec![(root.to_owned(), PathBuf::new())];
    let mut symlinks = HashMap::new();
    while let Some((directory, relative)) = pending.pop() {
        let read_directory = |cause| DirectoryLinksError::ReadDirectory {
            path: directory.clone(),
            cause,
        };
        for entry in fs::read_dir(&directory).map_err(read_directory)? {
            let entry = entry.map_err(read_directory)?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|cause| DirectoryLinksError::FileType {
                    path: path.clone(),
                    cause,
                })?;
            let entry_relative = relative.join(entry.file_name());
            if kind.is_symlink() {
                let link = fs::read_link(&path)
                    .map_err(|cause| DirectoryLinksError::ReadLink { path, cause })?;
                symlinks.insert(entry_relative, link);
            } else if kind.is_dir() {
                pending.push((path, entry_relative));
            }
        }
    }
    for (path, link) in &symlinks {
        validate_symlink_target(path, link, &symlinks).map_err(|cause| {
            DirectoryLinksError::UnsafeSymlink {
                path: path.clone(),
                link: link.clone(),
                cause,
            }
        })?;
    }
    Ok(())
}

fn ensure_no_existing_symlink(target: &Path, relative: &Path) -> Result<(), ExtractError> {
    let mut current = target.to_owned();
    for component in relative.components() {
        let PathComponent::Normal(part) = component else {
            continue;
        };
        current.push(part);
        if is_symlink(&current) {
            return Err(ExtractError::ExistingSymlink { path: current });
        }
    }
    Ok(())
}

/// Whether `path` is itself a symbolic link. A path that cannot be inspected, usually because it
/// does not exist yet, is not one.
fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tar::{Builder, EntryType, Header};

    use super::*;

    /// One entry of a test archive: its raw path, type, and contents or link target.
    enum Entry<'a> {
        File(&'a str, &'a [u8]),
        Directory(&'a str),
        Symlink(&'a str, Option<&'a str>),
        HardLink(&'a str, &'a str),
        /// A pax global extended header, which GitHub puts first in every source archive.
        PaxGlobalHeader(&'a str, &'a [u8]),
    }

    /// Builds a gzipped tar archive, writing each path verbatim so that unsafe paths survive.
    fn archive(entries: &[Entry<'_>]) -> Vec<u8> {
        let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = Builder::new(&mut compressed);
            for entry in entries {
                let mut header = Header::new_gnu();
                let (path, contents): (&str, &[u8]) = match *entry {
                    Entry::File(path, contents) => {
                        header.set_entry_type(EntryType::Regular);
                        header.set_mode(0o644);
                        (path, contents)
                    }
                    Entry::Directory(path) => {
                        header.set_entry_type(EntryType::Directory);
                        header.set_mode(0o755);
                        (path, &[])
                    }
                    Entry::Symlink(path, link) => {
                        header.set_entry_type(EntryType::Symlink);
                        if let Some(link) = link {
                            header.set_link_name(link).expect("set link target");
                        }
                        (path, &[])
                    }
                    Entry::HardLink(path, link) => {
                        header.set_entry_type(EntryType::Link);
                        header.set_link_name(link).expect("set link target");
                        (path, &[])
                    }
                    Entry::PaxGlobalHeader(path, records) => {
                        header.set_entry_type(EntryType::XGlobalHeader);
                        header.set_mode(0o644);
                        (path, records)
                    }
                };
                let name = &mut header.as_gnu_mut().expect("GNU header").name;
                name[..path.len()].copy_from_slice(path.as_bytes());
                header.set_size(contents.len() as u64);
                header.set_cksum();
                builder
                    .append(&header, contents)
                    .expect("append archive entry");
            }
            builder.finish().expect("finish archive");
        }
        compressed.finish().expect("finish compression")
    }

    fn io_cause(error: &dyn std::error::Error) -> Option<&io::Error> {
        error.source()?.downcast_ref::<io::Error>()
    }

    fn link_cause(error: &dyn std::error::Error) -> Option<&LinkTargetError> {
        error.source()?.downcast_ref::<LinkTargetError>()
    }

    #[test]
    fn resolves_pivots_before_parent_components_and_rejects_cycles() {
        let links = HashMap::from([
            (PathBuf::from("pivot"), PathBuf::from(".")),
            (PathBuf::from("cycle"), PathBuf::from("cycle")),
        ]);
        assert_eq!(
            validate_symlink_target(Path::new("escape"), Path::new("pivot/../outside"), &links),
            Err(LinkTargetError::Escapes)
        );
        assert_eq!(
            validate_symlink_target(Path::new("safe"), Path::new("pivot/file"), &links),
            Ok(())
        );
        assert_eq!(
            validate_symlink_target(Path::new("loop"), Path::new("cycle"), &links),
            Err(LinkTargetError::TooManyLinks)
        );
        assert_eq!(
            validate_symlink_target(Path::new("absolute"), Path::new("/etc/passwd"), &links),
            Err(LinkTargetError::Absolute)
        );
    }

    #[test]
    fn relocated_template_links_must_stay_inside_the_template() {
        let root = tempfile::tempdir().unwrap();
        let template = root.path().join("templates/backend");
        fs::create_dir_all(&template).unwrap();
        std::os::unix::fs::symlink("../outside", template.join("config")).unwrap();

        let error = validate_directory_symlinks(&template).unwrap_err();

        assert!(matches!(
            &error,
            DirectoryLinksError::UnsafeSymlink { path, link, cause: LinkTargetError::Escapes }
                if path == Path::new("config") && link == Path::new("../outside")
        ));
        assert_eq!(link_cause(&error), Some(&LinkTargetError::Escapes));
    }

    #[test]
    fn nested_template_links_resolve_from_their_own_directory() {
        let root = tempfile::tempdir().unwrap();
        let template = root.path().join("template");
        fs::create_dir_all(template.join("a/b")).unwrap();
        fs::write(template.join("file"), "inside").unwrap();
        std::os::unix::fs::symlink("../file", template.join("a/inside")).unwrap();
        validate_directory_symlinks(&template).expect("a link to a sibling of its parent is safe");

        std::os::unix::fs::symlink("../../../file", template.join("a/b/outside")).unwrap();
        let error = validate_directory_symlinks(&template).unwrap_err();
        assert!(matches!(
            &error,
            DirectoryLinksError::UnsafeSymlink { path, cause: LinkTargetError::Escapes, .. }
                if path == Path::new("a/b/outside")
        ));
    }

    #[test]
    fn an_unreadable_template_directory_keeps_the_io_cause() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");

        let error = validate_directory_symlinks(&missing).unwrap_err();

        assert!(matches!(
            &error,
            DirectoryLinksError::ReadDirectory { path, .. } if *path == missing
        ));
        assert_eq!(
            io_cause(&error).map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn rejects_a_symlink_escape_before_writing_any_entry() {
        let sandbox = tempfile::tempdir().expect("create archive sandbox");
        let extraction = sandbox.path().join("target");
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(&extraction).expect("create extraction directory");
        fs::create_dir_all(&outside).expect("create outside directory");
        let escaped = outside.join("escaped");
        fs::write(&escaped, "original").expect("write outside sentinel");
        let bytes = archive(&[
            Entry::Symlink("source/link", Some("../outside")),
            Entry::File("source/link/escaped", b"must remain inside"),
        ]);

        let error = extract_github_archive(&bytes, &extraction).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::EntryThroughSymlink { path, symlink }
                if path == Path::new("link/escaped") && symlink == Path::new("link")
        ));
        assert_eq!(fs::read_to_string(escaped).unwrap(), "original");
        assert!(
            fs::read_dir(extraction)
                .expect("read extraction directory")
                .next()
                .is_none()
        );
    }

    #[test]
    fn rejects_a_symlink_that_leaves_the_archive() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[Entry::Symlink("source/link", Some("../outside"))]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::UnsafeSymlink { path, link, cause: LinkTargetError::Escapes }
                if path == Path::new("link") && link == Path::new("../outside")
        ));
        assert_eq!(link_cause(&error), Some(&LinkTargetError::Escapes));
        assert!(fs::read_dir(extraction.path()).unwrap().next().is_none());
    }

    #[test]
    fn preserves_a_symlink_whose_target_stays_inside_the_archive() {
        let extraction = tempfile::tempdir().expect("create extraction directory");
        let bytes = archive(&[
            Entry::Directory("source/"),
            Entry::File("source/file", b"inside"),
            Entry::Symlink("source/link", Some("file")),
        ]);

        extract_github_archive(&bytes, extraction.path()).expect("extract safe archive");
        assert_eq!(
            fs::read_link(extraction.path().join("link")).unwrap(),
            Path::new("file")
        );
        assert_eq!(
            fs::read_to_string(extraction.path().join("link")).unwrap(),
            "inside"
        );
    }

    #[test]
    fn a_corrupt_archive_keeps_the_io_cause() {
        let extraction = tempfile::tempdir().unwrap();

        let error = extract_github_archive(b"not a gzip stream", extraction.path()).unwrap_err();

        assert!(matches!(error, ExtractError::ReadArchive { .. }));
        assert!(io_cause(&error).is_some());
        assert!(fs::read_dir(extraction.path()).unwrap().next().is_none());
    }

    #[test]
    fn rejects_an_entry_path_with_a_parent_component() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[Entry::File("source/../escaped", b"outside")]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::UnsafeEntryPath { path } if path == Path::new("source/../escaped")
        ));
    }

    #[test]
    fn strips_only_a_plain_top_level_directory() {
        let stripped =
            |path: &str| stripped_path(Path::new(path)).map_err(|error| error.to_string());
        assert_eq!(stripped("repo-sha/a/b"), Ok(PathBuf::from("a/b")));
        assert_eq!(stripped("./repo-sha/a"), Ok(PathBuf::from("a")));
        assert_eq!(stripped("././repo-sha/a"), Ok(PathBuf::from("a")));
        assert_eq!(stripped("repo-sha/"), Ok(PathBuf::new()));
        assert_eq!(stripped("./"), Ok(PathBuf::new()));
        assert_eq!(
            stripped("/etc/passwd"),
            Err("unsafe archive entry path '/etc/passwd'".to_owned())
        );
        assert_eq!(
            stripped("../repo-sha/a"),
            Err("unsafe archive entry path '../repo-sha/a'".to_owned())
        );
        assert_eq!(
            stripped("./../a"),
            Err("unsafe archive entry path './../a'".to_owned())
        );
    }

    #[test]
    fn rejects_an_entry_with_an_absolute_top_level_component() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::File("repo-sha/inside", b"inside"),
            Entry::File("/etc/escaped", b"outside"),
        ]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::UnsafeEntryPath { path } if path == Path::new("/etc/escaped")
        ));
        assert!(fs::read_dir(extraction.path()).unwrap().next().is_none());
    }

    #[test]
    fn rejects_an_entry_with_a_parent_top_level_component() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::File("repo-sha/inside", b"inside"),
            Entry::File("../escaped", b"outside"),
        ]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::UnsafeEntryPath { path } if path == Path::new("../escaped")
        ));
        assert!(fs::read_dir(extraction.path()).unwrap().next().is_none());
    }

    #[test]
    fn skips_leading_current_directory_components_before_the_top_level_directory() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::Directory("./"),
            Entry::Directory("./repo-sha/"),
            Entry::Directory("./repo-sha/nested/"),
            Entry::File("./repo-sha/x", b"top"),
            Entry::File("./repo-sha/nested/y", b"nested"),
        ]);

        extract_github_archive(&bytes, extraction.path()).expect("extract archive");

        assert_eq!(
            fs::read_to_string(extraction.path().join("x")).unwrap(),
            "top"
        );
        assert_eq!(
            fs::read_to_string(extraction.path().join("nested/y")).unwrap(),
            "nested"
        );
        assert!(!extraction.path().join("repo-sha").exists());
    }

    #[test]
    fn extracts_a_github_archive_below_its_top_level_directory() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::PaxGlobalHeader(
                "pax_global_header",
                b"52 comment=0123456789abcdef0123456789abcdef01234567\n",
            ),
            Entry::Directory("repo-sha/"),
            Entry::File("repo-sha/x", b"inside"),
        ]);

        extract_github_archive(&bytes, extraction.path()).expect("extract archive");

        let mut names = fs::read_dir(extraction.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["x"]);
        assert_eq!(
            fs::read_to_string(extraction.path().join("x")).unwrap(),
            "inside"
        );
    }

    #[test]
    fn rejects_a_duplicate_entry() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::File("source/file", b"first"),
            Entry::File("source/file", b"second"),
        ]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::DuplicateEntry { path } if path == Path::new("file")
        ));
    }

    #[test]
    fn rejects_a_hard_link_as_an_unsupported_entry_type() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[
            Entry::File("source/file", b"inside"),
            Entry::HardLink("source/link", "source/file"),
        ]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::UnsupportedEntryType { path, entry_type: EntryType::Link }
                if path == Path::new("link")
        ));
        assert!(fs::read_dir(extraction.path()).unwrap().next().is_none());
    }

    #[test]
    fn rejects_a_symlink_without_a_target() {
        let extraction = tempfile::tempdir().unwrap();
        let bytes = archive(&[Entry::Symlink("source/link", None)]);

        let error = extract_github_archive(&bytes, extraction.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::MissingLinkTarget { path } if path == Path::new("link")
        ));
    }

    #[test]
    fn refuses_a_target_that_is_a_symlink() {
        let sandbox = tempfile::tempdir().unwrap();
        let real = sandbox.path().join("real");
        let target = sandbox.path().join("target");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &target).unwrap();
        let bytes = archive(&[Entry::File("source/file", b"inside")]);

        let error = extract_github_archive(&bytes, &target).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::ExistingSymlink { path } if *path == target
        ));
        assert!(fs::read_dir(real).unwrap().next().is_none());
    }

    #[test]
    fn refuses_to_write_through_an_existing_symlink_in_the_target() {
        let sandbox = tempfile::tempdir().unwrap();
        let target = sandbox.path().join("target");
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, target.join("directory")).unwrap();
        let bytes = archive(&[Entry::File("source/directory/file", b"inside")]);

        let error = extract_github_archive(&bytes, &target).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::ExistingSymlink { path } if *path == target.join("directory")
        ));
        assert!(fs::read_dir(outside).unwrap().next().is_none());
    }

    #[test]
    fn a_target_that_cannot_be_created_keeps_the_io_cause() {
        let sandbox = tempfile::tempdir().unwrap();
        let file = sandbox.path().join("file");
        fs::write(&file, "not a directory").unwrap();
        let target = file.join("target");
        let bytes = archive(&[Entry::File("source/file", b"inside")]);

        let error = extract_github_archive(&bytes, &target).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::CreateTarget { path, .. } if *path == target
        ));
        assert!(io_cause(&error).is_some());
    }

    #[test]
    fn an_entry_that_cannot_be_written_keeps_its_destination_and_cause() {
        let target = tempfile::tempdir().unwrap();
        fs::create_dir_all(target.path().join("file/occupied")).unwrap();
        let bytes = archive(&[Entry::File("source/file", b"inside")]);

        let error = extract_github_archive(&bytes, target.path()).unwrap_err();

        assert!(matches!(
            &error,
            ExtractError::Unpack { path, .. } if *path == target.path().join("file")
        ));
        assert!(io_cause(&error).is_some());
    }
}
