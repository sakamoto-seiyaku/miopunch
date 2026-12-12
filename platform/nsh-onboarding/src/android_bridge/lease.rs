//! Android host lease transitions, serialized by the caller.
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Start {
    Started,
    AlreadyRunning,
    MissingIdentity,
    StartFailed(String),
}

pub(super) fn start(
    directory: &Path,
    active: Option<&Path>,
    open: impl FnOnce() -> Result<(), String>,
) -> Start {
    if let Some(active) = active {
        return match directory.canonicalize() {
            Ok(requested) if requested == active => Start::AlreadyRunning,
            Ok(_) => Start::StartFailed("另一个节点目录已在运行。".into()),
            Err(error) => Start::StartFailed(error.to_string()),
        };
    }
    match directory.join("node.key").metadata() {
        Ok(key) if key.is_file() => {}
        Ok(_) => return Start::StartFailed("节点身份不是普通文件。".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Start::MissingIdentity;
        }
        Err(error) => return Start::StartFailed(error.to_string()),
    }
    match open() {
        Ok(()) => Start::Started,
        Err(error) => Start::StartFailed(error),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stop {
    AlreadyStopped,
    Released,
    Failed(String),
}

pub(super) fn stop<H>(host: Option<H>, retire: impl FnOnce(H) -> Result<(), String>) -> Stop {
    match host {
        None => Stop::AlreadyStopped,
        Some(host) => match retire(host) {
            Ok(()) => Stop::Released,
            Err(error) => Stop::Failed(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, rc::Rc};

    #[test]
    fn start_requires_identity_and_reuses_only_the_held_directory() {
        let dir =
            std::env::temp_dir().join(format!("miocube-android-lease-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let held = dir.canonicalize().unwrap();

        assert_eq!(
            start(&dir, None, || panic!("opened without identity")),
            Start::MissingIdentity
        );
        fs::write(dir.join("node.key"), b"test identity").unwrap();
        assert_eq!(
            start(&dir, None, || Err("open failed".into())),
            Start::StartFailed("open failed".into())
        );
        assert_eq!(start(&dir, None, || Ok(())), Start::Started);
        assert_eq!(
            start(&dir.join("."), Some(&held), || panic!("opened twice")),
            Start::AlreadyRunning
        );
        assert!(matches!(
            start(dir.parent().unwrap(), Some(&held), || panic!(
                "replaced live host"
            )),
            Start::StartFailed(_)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retirement_failure_does_not_keep_the_lease() {
        let mut slot = Some(Rc::new(()));
        let lease = Rc::downgrade(slot.as_ref().unwrap());
        assert_eq!(
            stop(slot.take(), |_| Err("retire failed".into())),
            Stop::Failed("retire failed".into())
        );
        assert!(lease.upgrade().is_none());
        assert_eq!(
            stop(slot.take(), |_| panic!("retired twice")),
            Stop::AlreadyStopped
        );
    }

    #[test]
    fn successful_retirement_releases_without_a_warning() {
        assert_eq!(stop(Some(()), |_| Ok(())), Stop::Released);
    }
}
