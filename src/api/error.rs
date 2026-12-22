use std::time::Duration;

/// Errors from mail.com. Messages never contain URLs' query strings, tokens or passwords.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("mail.com rejected the email address or password")]
    BadCredentials,
    #[error("mail.com asks for a two-factor code, but no setup key is stored")]
    CodeNeeded,
    #[error("mail.com rejected the two-factor code; is the clock of this computer right?")]
    CodeRejected,
    #[error("mail.com did not complete the login: {0}")]
    LoginBlocked(String),
    #[error("not logging in again yet, the last login was too recent")]
    LoginThrottled,
    #[error("the mail.com session has expired")]
    SessionExpired,
    #[error("mail.com asked us to slow down")]
    RateLimited(Option<Duration>),
    #[error("{what} failed with HTTP status {status}")]
    Status { what: &'static str, status: u16 },
    #[error("mail.com answered with HTTP status {status}, {reason}")]
    Refused { status: u16, reason: String },
    #[error("unexpected answer from mail.com: {0}")]
    Unexpected(String),
    #[error("refusing to contact unexpected host {0}")]
    ForbiddenHost(String),
    #[error("network error: {0}")]
    Network(reqwest::Error),
}

impl ApiError {
    /// A copy of the error, if trying again cannot help until the user does something.
    pub fn final_copy(&self) -> Option<Self> {
        match self {
            Self::BadCredentials => Some(Self::BadCredentials),
            Self::CodeNeeded => Some(Self::CodeNeeded),
            Self::CodeRejected => Some(Self::CodeRejected),
            _ => None,
        }
    }
}

/// Sending the same mail twice is worse than having to look whether it was sent,
/// so failures say which of the two it is.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("The mail was not sent: {0}")]
    NotSent(ApiError),
    #[error(
        "It is unclear whether the mail was sent ({0}). \
         Look into the Sent folder on mail.com before you try again"
    )]
    Unclear(ApiError),
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        // URLs can carry the session id, so drop them before anything gets logged.
        ApiError::Network(e.without_url())
    }
}
