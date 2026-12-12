#[cfg(target_os = "android")]
mod jni;
#[cfg(target_os = "android")]
pub(crate) use jni::*;

#[cfg(any(test, feature = "host-runtime"))]
mod lease;

#[cfg(target_os = "android")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AndroidHostState {
    Running,
    Starting,
    Stopping,
    Stopped,
    Failed(String),
}

#[cfg(target_os = "android")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DownloadExportStage {
    ReadSource,
    Reserve,
    Copy,
    Publish,
    Journal,
}

#[cfg(target_os = "android")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DownloadExportState {
    PrivateReceived,
    Reserved {
        pending_uri: String,
        candidate_name: String,
    },
    Copied {
        pending_uri: String,
        candidate_name: String,
        bytes: u64,
    },
    Published {
        uri: String,
        display_name: String,
        relative_path: String,
    },
    Failed {
        stage: DownloadExportStage,
        error: String,
        pending_uri: Option<String>,
        cleanup_attempted: bool,
    },
}
