use alloc::string::String;

use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentBlocker {
    pub code: String,
    pub subject: String,
    pub message: String,
}

pub(crate) fn blocker(code: impl AsRef<str>, subject: &str, message: impl Into<String>) -> ComponentBlocker {
    let code = code.as_ref();
    let message = message.into();
    debug_assert!(!code.is_empty());
    debug_assert!(!message.is_empty());
    ComponentBlocker {
        code: String::from(code),
        subject: String::from(subject),
        message,
    }
}
