//! Errors of the plugin install service that a client tells apart by reason.

use proto::jobworkerp::data::PluginInstallUnavailableReason;
use std::collections::HashMap;
use std::fmt;

/// The `google.rpc.ErrorInfo` reason of a plugin install error, listed with
/// its status code in the proto of `PluginService`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginInstallErrorReason {
    InvalidHeader,
    SizeMismatch,
    Sha256Mismatch,
    NotV2Plugin,
    ArchMismatch,
    UnexpectedMessage,
    Disabled,
    Scalable,
    RunnerNameTaken,
    RunnerNameChanged,
    AmbiguousRunner,
    InUse,
    LoadFailed,
    NoSpace,
    TooLarge,
    ReceiveStalled,
    PluginNotFound,
}

/// The status code class of a reason, kept free of the gRPC types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginInstallErrorClass {
    InvalidArgument,
    FailedPrecondition,
    ResourceExhausted,
    DeadlineExceeded,
    NotFound,
}

impl PluginInstallErrorReason {
    pub const ALL: [Self; 17] = [
        Self::InvalidHeader,
        Self::SizeMismatch,
        Self::Sha256Mismatch,
        Self::NotV2Plugin,
        Self::ArchMismatch,
        Self::UnexpectedMessage,
        Self::Disabled,
        Self::Scalable,
        Self::RunnerNameTaken,
        Self::RunnerNameChanged,
        Self::AmbiguousRunner,
        Self::InUse,
        Self::LoadFailed,
        Self::NoSpace,
        Self::TooLarge,
        Self::ReceiveStalled,
        Self::PluginNotFound,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidHeader => "INVALID_HEADER",
            Self::SizeMismatch => "SIZE_MISMATCH",
            Self::Sha256Mismatch => "SHA256_MISMATCH",
            Self::NotV2Plugin => "NOT_V2_PLUGIN",
            Self::ArchMismatch => "ARCH_MISMATCH",
            Self::UnexpectedMessage => "UNEXPECTED_MESSAGE",
            Self::Disabled => "DISABLED",
            Self::Scalable => "SCALABLE",
            Self::RunnerNameTaken => "RUNNER_NAME_TAKEN",
            Self::RunnerNameChanged => "RUNNER_NAME_CHANGED",
            Self::AmbiguousRunner => "AMBIGUOUS_RUNNER",
            Self::InUse => "IN_USE",
            Self::LoadFailed => "LOAD_FAILED",
            Self::NoSpace => "NO_SPACE",
            Self::TooLarge => "TOO_LARGE",
            Self::ReceiveStalled => "RECEIVE_STALLED",
            Self::PluginNotFound => "PLUGIN_NOT_FOUND",
        }
    }

    pub fn class(self) -> PluginInstallErrorClass {
        use PluginInstallErrorClass::*;
        match self {
            Self::InvalidHeader
            | Self::SizeMismatch
            | Self::Sha256Mismatch
            | Self::NotV2Plugin
            | Self::ArchMismatch
            | Self::UnexpectedMessage => InvalidArgument,
            Self::Disabled
            | Self::Scalable
            | Self::RunnerNameTaken
            | Self::RunnerNameChanged
            | Self::AmbiguousRunner
            | Self::InUse
            | Self::LoadFailed => FailedPrecondition,
            Self::NoSpace | Self::TooLarge => ResourceExhausted,
            Self::ReceiveStalled => DeadlineExceeded,
            Self::PluginNotFound => NotFound,
        }
    }
}

impl From<PluginInstallUnavailableReason> for PluginInstallErrorReason {
    fn from(reason: PluginInstallUnavailableReason) -> Self {
        match reason {
            PluginInstallUnavailableReason::Scalable => Self::Scalable,
            PluginInstallUnavailableReason::Disabled
            | PluginInstallUnavailableReason::Unspecified => Self::Disabled,
        }
    }
}

/// A plugin install failure with its reason. Failures without one (I/O,
/// database) stay plain errors and reach clients as internal errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallError {
    pub reason: PluginInstallErrorReason,
    pub message: String,
    pub metadata: HashMap<String, String>,
}

impl PluginInstallError {
    pub fn new(reason: PluginInstallErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            metadata: HashMap::new(),
        }
    }

    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// The reason of `error` if it is a plugin install error.
    pub fn reason_of(error: &anyhow::Error) -> Option<PluginInstallErrorReason> {
        error.downcast_ref::<Self>().map(|e| e.reason)
    }
}

impl fmt::Display for PluginInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.message)
    }
}

impl std::error::Error for PluginInstallError {}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE_PROTO: &str =
        include_str!("../../../../proto/protobuf/jobworkerp/service/plugin.proto");

    fn proto_code(class: PluginInstallErrorClass) -> &'static str {
        match class {
            PluginInstallErrorClass::InvalidArgument => "INVALID_ARGUMENT",
            PluginInstallErrorClass::FailedPrecondition => "FAILED_PRECONDITION",
            PluginInstallErrorClass::ResourceExhausted => "RESOURCE_EXHAUSTED",
            PluginInstallErrorClass::DeadlineExceeded => "DEADLINE_EXCEEDED",
            PluginInstallErrorClass::NotFound => "NOT_FOUND",
        }
    }

    /// Clients rely on the proto's list, so it must match what is returned.
    #[test]
    fn every_reason_is_listed_under_its_code_in_the_proto() {
        for reason in PluginInstallErrorReason::ALL {
            let code = proto_code(reason.class());
            let line = SERVICE_PROTO
                .lines()
                .find(|line| line.starts_with(&format!("// {code}:")))
                .unwrap_or_else(|| panic!("no line for {code}"));
            assert!(
                line.split([':', ',', ' '])
                    .any(|word| word == reason.as_str()),
                "{} is not listed under {code}: {line}",
                reason.as_str()
            );
        }
        let listed = SERVICE_PROTO
            .lines()
            .filter(|line| line.starts_with("// ") && line.contains(':'))
            .filter(|line| {
                [
                    "INVALID_ARGUMENT",
                    "FAILED_PRECONDITION",
                    "RESOURCE_EXHAUSTED",
                ]
                .iter()
                .chain(&["DEADLINE_EXCEEDED", "NOT_FOUND"])
                .any(|code| line.starts_with(&format!("// {code}:")))
            })
            .flat_map(|line| line.split_once(':').unwrap().1.split(','))
            .count();
        assert_eq!(listed, PluginInstallErrorReason::ALL.len());
    }

    #[test]
    fn unavailable_reasons_map_to_their_error_reasons() {
        assert_eq!(
            PluginInstallErrorReason::from(PluginInstallUnavailableReason::Disabled),
            PluginInstallErrorReason::Disabled
        );
        assert_eq!(
            PluginInstallErrorReason::from(PluginInstallUnavailableReason::Scalable),
            PluginInstallErrorReason::Scalable
        );
    }

    #[test]
    fn the_reason_is_found_through_anyhow() {
        let error = anyhow::Error::from(PluginInstallError::new(
            PluginInstallErrorReason::TooLarge,
            "too large",
        ));
        assert_eq!(
            PluginInstallError::reason_of(&error),
            Some(PluginInstallErrorReason::TooLarge)
        );
        assert_eq!(
            PluginInstallError::reason_of(&anyhow::anyhow!("other")),
            None
        );
    }
}
