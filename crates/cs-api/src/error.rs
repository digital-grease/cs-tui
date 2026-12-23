use serde::Deserialize;

pub type Result<T> = std::result::Result<T, ApiError>;

/// API-level error codes, per § Error Codes of the v0.8.6 spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    Banned,
    /// The account's email address is not verified (403). Added in v0.8.4; see
    /// § Access, whose recovery path is `POST /v1/auth/resend-verification`.
    EmailNotVerified,
    NotFound,
    ValidationError,
    Conflict,
    RateLimited,
    InternalError,
    /// Upstream service (e.g. search) unavailable (502). Added in v0.7.
    BadGateway,
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    #[must_use]
    pub fn http_status(self) -> u16 {
        match self {
            Self::Unauthorized => 401,
            Self::Forbidden | Self::Banned | Self::EmailNotVerified => 403,
            Self::NotFound => 404,
            Self::ValidationError => 400,
            Self::Conflict => 409,
            Self::RateLimited => 429,
            Self::BadGateway => 502,
            Self::InternalError | Self::Unknown => 500,
        }
    }
}

/// Why the server refuses this account outright (v0.9.8 § Login, § Refresh
/// Token).
///
/// These are not refusals of one action. Login, refresh and "every
/// authenticated endpoint" answer with them, so a client that receives one has
/// no session left to use, and has to say why rather than reporting the action
/// the user happened to try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    /// `403 BANNED`: the account is banned or disabled.
    Banned,
    /// `403 FORBIDDEN`, `Account is deleted`.
    Deleted,
    /// `403 FORBIDDEN`, `Account is scheduled for deletion. Sign in again to
    /// keep it.` Signing in during the 30-day grace period cancels the
    /// deletion, so on any call but login the cure is to sign in again. On
    /// login itself it means the cancellation failed.
    DeletionPending,
}

impl AccountStatus {
    /// Recognise an account refusal from an error envelope.
    ///
    /// `BANNED` is unambiguous. The two deletion states share `FORBIDDEN` with
    /// every ordinary "not allowed to do that", so they are told apart by the
    /// documented message. Case and surrounding space are ignored, but both
    /// are matched from the start of the sentence: a refusal that merely
    /// mentions somebody else's deletion must not sign the reader out.
    #[must_use]
    pub fn classify(code: ErrorCode, message: &str) -> Option<Self> {
        match code {
            ErrorCode::Banned => Some(Self::Banned),
            ErrorCode::Forbidden => {
                let m = message.trim().to_ascii_lowercase();
                if m.starts_with("account is scheduled for deletion") {
                    Some(Self::DeletionPending)
                } else if m.starts_with("account is deleted")
                    || m.starts_with("account was deleted")
                {
                    Some(Self::Deleted)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// What to tell someone whose session just ended for this reason.
    #[must_use]
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Banned => "your account is banned or disabled",
            Self::Deleted => "this account has been deleted",
            Self::DeletionPending => {
                "your account is scheduled for deletion, sign in again to keep it"
            }
        }
    }

    /// What to tell someone whose *login* was refused for this reason.
    ///
    /// Differs from [`Self::user_message`] for one state only: a login is what
    /// cancels a pending deletion, so `DeletionPending` answering a login means
    /// the cancellation itself failed, and "sign in again" is not advice the
    /// login screen can usefully repeat.
    #[must_use]
    pub fn login_message(self) -> &'static str {
        match self {
            Self::DeletionPending => {
                "your account is scheduled for deletion and signing in couldn't cancel it, try again or sign in on the website"
            }
            other => other.user_message(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("api {code:?} ({status}): {message}")]
    Api {
        code: ErrorCode,
        message: String,
        status: u16,
    },

    /// The server refused the account itself, not the request (see
    /// [`AccountStatus`]). Kept out of [`ApiError::Api`] on purpose: callers
    /// read a `403 FORBIDDEN` there as "not allowed to do *this*", and
    /// reporting "that isn't your message" to someone whose account was just
    /// deleted would be both wrong and the only thing they were told.
    #[error("account {status:?}: {message}")]
    Account {
        status: AccountStatus,
        message: String,
    },

    #[error("rate limited; retry after {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },

    #[error("unauthorized — token missing, invalid, or expired")]
    Unauthorized,

    /// The sign-in this request belonged to ended before it went out, so it
    /// was dropped rather than sent as whoever is signed in now.
    #[error("signed out before the request was sent")]
    SignedOut,

    #[error("not yet implemented")]
    NotImplemented,

    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),

    #[error("decode: {0}")]
    Decode(#[from] serde_json::Error),

    #[error("config: {0}")]
    Config(String),
}

impl ApiError {
    #[must_use]
    pub fn is_unauthorized(&self) -> bool {
        matches!(
            self,
            Self::Unauthorized
                | Self::Api {
                    code: ErrorCode::Unauthorized,
                    ..
                }
        )
    }

    /// The account refusal this error carries, if it is one. See
    /// [`AccountStatus`].
    #[must_use]
    pub fn account_status(&self) -> Option<AccountStatus> {
        match self {
            Self::Account { status, .. } => Some(*status),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_rate_limited(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::Api {
                    code: ErrorCode::RateLimited,
                    ..
                }
        )
    }

    /// A transport/network-layer failure (DNS, connection refused, TLS, timeout)
    /// — i.e. we never got an HTTP response. Distinct from an error *status*
    /// returned by the server, which means we're online.
    #[must_use]
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    /// The server-advertised wait before retrying, when this is a rate-limit
    /// error that carried a `Retry-After`. `None` for every other error and for
    /// rate-limit errors with no retry hint.
    #[must_use]
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_secs } => Some(*retry_after_secs),
            _ => None,
        }
    }

    /// A short, human-facing message suitable for a toast or status line —
    /// unlike `Display`, it omits status codes and Rust error chains. For
    /// validation/conflict errors the server's own message is usually the most
    /// helpful text, so it's preserved when present.
    #[must_use]
    pub fn user_message(&self) -> String {
        let server_or = |message: &str, fallback: &str| {
            let m = message.trim();
            if m.is_empty() {
                fallback.to_string()
            } else {
                m.to_string()
            }
        };
        match self {
            Self::Api { code, message, .. } => match code {
                ErrorCode::ValidationError => server_or(message, "that didn't pass validation"),
                ErrorCode::Conflict => server_or(message, "that already exists"),
                ErrorCode::NotFound => "not found".to_string(),
                ErrorCode::Forbidden => "you're not allowed to do that".to_string(),
                ErrorCode::Banned => "your account is banned".to_string(),
                // § Access: the fix is to click the link in the verification
                // mail, or to ask for a fresh one via Resend Verification Email.
                ErrorCode::EmailNotVerified => {
                    "verify your email address to use the API, check your inbox or resend the verification email"
                        .to_string()
                }
                ErrorCode::Unauthorized => "session expired — please sign in again".to_string(),
                ErrorCode::RateLimited => "rate limited — slow down a moment".to_string(),
                ErrorCode::InternalError => "the server hit an error — try again".to_string(),
                ErrorCode::BadGateway => {
                    "a server-side service is unavailable — try again".to_string()
                }
                ErrorCode::Unknown => server_or(message, "something went wrong"),
            },
            Self::Account { status, .. } => status.user_message().to_string(),
            Self::RateLimited { retry_after_secs } => {
                format!("rate limited — retry after {retry_after_secs}s")
            }
            Self::Unauthorized => "session expired — please sign in again".to_string(),
            Self::SignedOut => "you signed out before this was sent".to_string(),
            Self::NotImplemented => "not available yet".to_string(),
            Self::Transport(_) => "can't reach the server — check your connection".to_string(),
            Self::Decode(_) => "the server sent something unexpected".to_string(),
            Self::Config(m) => format!("configuration problem: {m}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_deserializes_screaming_snake() {
        let code: ErrorCode = serde_json::from_str("\"VALIDATION_ERROR\"").unwrap();
        assert_eq!(code, ErrorCode::ValidationError);
    }

    #[test]
    fn unknown_error_code_falls_through() {
        let code: ErrorCode = serde_json::from_str("\"SOMETHING_NEW\"").unwrap();
        assert_eq!(code, ErrorCode::Unknown);
    }

    #[test]
    fn http_status_mapping() {
        assert_eq!(ErrorCode::Unauthorized.http_status(), 401);
        assert_eq!(ErrorCode::RateLimited.http_status(), 429);
        assert_eq!(ErrorCode::BadGateway.http_status(), 502);
    }

    #[test]
    fn bad_gateway_deserializes() {
        let code: ErrorCode = serde_json::from_str("\"BAD_GATEWAY\"").unwrap();
        assert_eq!(code, ErrorCode::BadGateway);
    }

    #[test]
    fn email_not_verified_deserializes() {
        let code: ErrorCode = serde_json::from_str("\"EMAIL_NOT_VERIFIED\"").unwrap();
        assert_eq!(code, ErrorCode::EmailNotVerified);
    }

    #[test]
    fn email_not_verified_is_a_403() {
        assert_eq!(ErrorCode::EmailNotVerified.http_status(), 403);
        // And the user-facing copy points at the recovery path rather than
        // repeating the code.
        let msg = ApiError::Api {
            code: ErrorCode::EmailNotVerified,
            message: "Email not verified".into(),
            status: 403,
        }
        .user_message();
        assert!(msg.contains("verify your email"), "got {msg:?}");
        assert!(msg.contains("resend"), "got {msg:?}");
    }

    #[test]
    fn account_refusals_are_classified_from_the_documented_envelopes() {
        // v0.9.8 § Login lists exactly these three.
        assert_eq!(
            AccountStatus::classify(ErrorCode::Banned, "Account banned"),
            Some(AccountStatus::Banned)
        );
        assert_eq!(
            AccountStatus::classify(ErrorCode::Forbidden, "Account is deleted"),
            Some(AccountStatus::Deleted)
        );
        assert_eq!(
            AccountStatus::classify(
                ErrorCode::Forbidden,
                "Account is scheduled for deletion. Sign in again to keep it."
            ),
            Some(AccountStatus::DeletionPending)
        );
        // Loose on case and punctuation, so a reworded sentence still reads as
        // an account refusal.
        assert_eq!(
            AccountStatus::classify(ErrorCode::Forbidden, "  account is deleted.  "),
            Some(AccountStatus::Deleted)
        );
    }

    #[test]
    fn an_ordinary_forbidden_is_not_an_account_refusal() {
        for message in [
            "Not allowed",
            "You can only delete your own messages",
            "",
            "Replies are disabled for this entry",
        ] {
            assert_eq!(
                AccountStatus::classify(ErrorCode::Forbidden, message),
                None,
                "{message:?}"
            );
        }
        // The deletion wording under another code is not one either.
        assert_eq!(
            AccountStatus::classify(ErrorCode::NotFound, "Account is deleted"),
            None
        );
    }

    #[test]
    fn another_accounts_deletion_is_not_the_readers_own() {
        // Both messages are matched as the sentence they are, from the start,
        // so a 403 that merely mentions somebody else's deletion (say, from
        // starting a C-Mail with them) does not sign the reader out.
        for message in [
            "That user's account is scheduled for deletion",
            "The recipient's account is deleted",
        ] {
            assert_eq!(
                AccountStatus::classify(ErrorCode::Forbidden, message),
                None,
                "{message}"
            );
        }
    }

    #[test]
    fn account_errors_explain_themselves() {
        let e = ApiError::Account {
            status: AccountStatus::Banned,
            message: "Account banned".into(),
        };
        assert_eq!(e.account_status(), Some(AccountStatus::Banned));
        assert!(e.user_message().contains("banned"));
        assert!(!e.is_unauthorized());

        // Mid-session, the cure for a pending deletion is to sign in again; on
        // the login screen, that is what just failed.
        let pending = AccountStatus::DeletionPending;
        assert!(pending.user_message().contains("sign in again"));
        assert!(!pending.login_message().contains("sign in again"));
        assert!(pending.login_message().contains("website"));
        assert_eq!(
            AccountStatus::Deleted.login_message(),
            AccountStatus::Deleted.user_message()
        );
    }

    #[test]
    fn retry_after_only_set_for_rate_limited() {
        assert_eq!(
            ApiError::RateLimited {
                retry_after_secs: 30
            }
            .retry_after_secs(),
            Some(30)
        );
        assert_eq!(ApiError::Unauthorized.retry_after_secs(), None);
        assert_eq!(
            ApiError::Api {
                code: ErrorCode::RateLimited,
                message: "slow down".into(),
                status: 429,
            }
            .retry_after_secs(),
            None,
            "the envelope-coded form carries no retry hint"
        );
    }

    #[test]
    fn user_message_is_friendly_and_keeps_server_detail() {
        // Transport errors never leak the reqwest chain to users.
        let t = ApiError::Config("x".into()); // stand-in non-transport
        assert!(!t.user_message().contains("api "));

        // Validation/conflict keep the server's specific message when present…
        let v = ApiError::Api {
            code: ErrorCode::ValidationError,
            message: "Content cannot be empty".into(),
            status: 400,
        };
        assert_eq!(v.user_message(), "Content cannot be empty");

        // …and fall back to friendly copy when the server said nothing.
        let v_empty = ApiError::Api {
            code: ErrorCode::ValidationError,
            message: String::new(),
            status: 400,
        };
        assert_eq!(v_empty.user_message(), "that didn't pass validation");

        // Status codes / "api CODE (404)" never appear in the user copy.
        let nf = ApiError::Api {
            code: ErrorCode::NotFound,
            message: "x".into(),
            status: 404,
        };
        assert_eq!(nf.user_message(), "not found");

        // Rate-limit keeps the retry hint (and the "retry after Ns" phrasing).
        assert!(ApiError::RateLimited {
            retry_after_secs: 12
        }
        .user_message()
        .contains("retry after 12s"));
    }

    #[test]
    fn classification_helpers_partition_variants() {
        let rl = ApiError::RateLimited {
            retry_after_secs: 5,
        };
        assert!(rl.is_rate_limited() && !rl.is_transport() && !rl.is_unauthorized());

        let un = ApiError::Unauthorized;
        assert!(un.is_unauthorized() && !un.is_transport() && !un.is_rate_limited());

        let nf = ApiError::Api {
            code: ErrorCode::NotFound,
            message: "missing".into(),
            status: 404,
        };
        assert!(!nf.is_transport() && !nf.is_unauthorized() && !nf.is_rate_limited());
    }
}
