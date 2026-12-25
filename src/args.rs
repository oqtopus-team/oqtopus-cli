//! Argument helpers shared by every command family.

use std::ffi::OsString;

/// Decodes the process arguments after the program name, rejecting any that is not UTF-8.
pub(crate) fn decode_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Vec<String>, DecodeArgsError> {
    args.into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|argument| DecodeArgsError::NotUtf8 { argument })
        })
        .collect()
}

/// Why the process arguments could not be decoded.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DecodeArgsError {
    /// `argument` is not valid UTF-8.
    #[error("command-line arguments must be valid UTF-8.")]
    NotUtf8 { argument: OsString },
}

/// Reports whether an invocation asks for usage text instead of an operation.
pub(crate) fn is_help(args: &[String]) -> bool {
    args.first()
        .is_some_and(|arg| matches!(arg.as_str(), "help" | "--help"))
}

/// Returns the sole non-empty argument, or `None` when the invocation names no single target.
pub(crate) fn single_target(args: &[String]) -> Option<&str> {
    (args.len() == 1 && !args[0].is_empty()).then(|| args[0].as_str())
}

/// Resolves a target to its entry in a domain's service inventory, rejecting unknown names.
pub(crate) fn validate_member<'a>(
    target: &str,
    services: &[&'a str],
) -> Result<&'a str, ValidateMemberError> {
    services
        .iter()
        .copied()
        .find(|service| *service == target)
        .ok_or_else(|| ValidateMemberError::Unknown {
            target: target.to_owned(),
        })
}

/// Why a target does not name a member of a service inventory.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ValidateMemberError {
    /// `target` is not in the inventory.
    #[error("unknown service: {target}")]
    Unknown { target: String },
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    #[test]
    fn utf8_arguments_decode_in_order() {
        let args = decode_args(["backend".into(), "status".into()]).expect("UTF-8 arguments");

        assert_eq!(args, ["backend", "status"]);
    }

    #[test]
    fn a_non_utf8_argument_is_rejected_and_kept() {
        let invalid = OsString::from_vec(vec![b'a', 0xff]);

        let error = decode_args(["backend".into(), invalid.clone()]).expect_err("not UTF-8");

        assert!(matches!(
            &error,
            DecodeArgsError::NotUtf8 { argument } if *argument == invalid
        ));
        assert_eq!(
            error.to_string(),
            "command-line arguments must be valid UTF-8."
        );
    }

    #[test]
    fn a_member_resolves_to_the_inventory_entry() {
        assert_eq!(validate_member("user", &["db", "user"]).ok(), Some("user"));
    }

    #[test]
    fn an_unknown_member_keeps_the_target() {
        let error = validate_member("nope", &["db", "user"]).expect_err("not in the inventory");

        assert!(matches!(
            &error,
            ValidateMemberError::Unknown { target } if target == "nope"
        ));
        assert_eq!(error.to_string(), "unknown service: nope");
    }
}
