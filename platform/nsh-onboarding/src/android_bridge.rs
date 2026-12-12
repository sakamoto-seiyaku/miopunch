#[cfg_attr(not(any(test, feature = "host-runtime")), allow(dead_code))]
pub(crate) mod downloads;

#[cfg(target_os = "android")]
mod jni;
#[cfg(target_os = "android")]
pub(crate) use jni::*;

#[cfg(any(test, feature = "host-runtime"))]
mod lease;

#[cfg(any(test, feature = "host-runtime"))]
pub(crate) use lease::AndroidHostSnapshot;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum AndroidHostState {
    Running,
    Starting,
    Stopping,
    #[default]
    Stopped,
    Failed(String),
}
