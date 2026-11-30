//! herdrd is a fork that must coexist with the official Herdr install.
//!
//! Official updates, integration writes, and any path that resolves into the
//! official config or state directories are refused here, in one place.

use std::io;
use std::path::{Path, PathBuf};

/// Single switch for every official network update path (self-update, version
/// checks, release prompts, agent manifest downloads).
pub(crate) const OFFICIAL_UPDATES_ENABLED: bool = false;

pub(crate) const OFFICIAL_UPDATES_DISABLED: &str =
    "herdrd does not use the official Herdr update channel; rebuild the fork from source instead";

/// Integrations write hooks into shared agent config that the official Herdr
/// install also manages, so the fork never runs the public install gate.
pub(crate) fn ensure_integration_writes_allowed() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "herdrd does not install or remove agent integrations; they write to shared agent config owned by the official Herdr install",
    ))
}

/// Resolve symlinks through the longest existing prefix. A dangling symlink or
/// a `..` after a missing component (no file name to pop) cannot be resolved
/// safely, so both fail.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format!("cannot read current directory: {err}"))?
            .join(path)
    };

    let mut existing = absolute.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut resolved = loop {
        match std::fs::canonicalize(&existing) {
            Ok(real) => break real,
            Err(_) => {
                if std::fs::symlink_metadata(&existing).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err(format!("{} is a dangling symlink", existing.display()));
                }
                match (existing.file_name(), existing.parent()) {
                    (Some(name), Some(parent)) => {
                        tail.push(name.to_owned());
                        existing = parent.to_path_buf();
                    }
                    _ => return Err(format!("{} cannot be resolved", absolute.display())),
                }
            }
        }
    };
    for name in tail.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

fn check_root(root: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "herdrd root must not be a symlink: {}",
            root.display()
        ));
    }
    Ok(())
}

/// Allow only paths whose canonical form lies strictly below the canonical fork root.
fn check_inside(label: &str, path: &Path, root: &Path) -> Result<(), String> {
    check_root(root)?;
    let resolved_root = resolve(root).map_err(|err| format!("herdrd config root: {err}"))?;
    let resolved = resolve(path).map_err(|err| format!("{label}: {err}"))?;
    if resolved != resolved_root && resolved.starts_with(&resolved_root) {
        Ok(())
    } else {
        Err(format!(
            "{label} resolves to {}, outside the herdrd config root {}",
            resolved.display(),
            resolved_root.display()
        ))
    }
}

/// Every override that selects a socket or config file must stay inside the
/// fork's own config root, so no override can address an official server.
pub(crate) fn verify_environment() -> Result<(), String> {
    let root = crate::config::config_dir();
    check_root(&root)?;
    check_root(&crate::config::state_dir())?;
    check_inside("config file", &crate::config::config_path(), &root)?;
    for var in [
        crate::config::CONFIG_PATH_ENV_VAR,
        crate::api::SOCKET_PATH_ENV_VAR,
        crate::server::socket_paths::CLIENT_SOCKET_PATH_ENV_VAR,
    ] {
        if let Some(value) = std::env::var_os(var) {
            check_inside(var, &PathBuf::from(value), &root)?;
        }
    }
    Ok(())
}

/// After `--session` is applied: the sockets this process will actually use,
/// including a session directory that is a symlink out of the root.
pub(crate) fn verify_active_sockets() -> Result<(), String> {
    let root = crate::config::config_dir();
    check_inside(
        "API socket",
        &crate::session::active_api_socket_path(),
        &root,
    )?;
    check_inside(
        "client socket",
        &crate::server::socket_paths::client_socket_path(),
        &root,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("herdrd-isolation-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("herdrd");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(base.join("herdr")).unwrap();
        (std::fs::canonicalize(base).unwrap(), root)
    }

    #[test]
    fn official_updates_are_off() {
        const { assert!(!OFFICIAL_UPDATES_ENABLED) };
        let err = crate::update::self_update(Default::default()).unwrap_err();
        assert!(err.starts_with("self-update is disabled"), "{err}");
        assert!(
            crate::integration::uninstall_target(crate::api::schema::IntegrationTarget::Pi)
                .is_err()
        );
    }

    #[test]
    fn allows_paths_strictly_inside_the_root() {
        let (base, _) = scratch("allow");
        let root = base.join("herdrd");
        assert!(check_inside("socket", &root.join("herdr.sock"), &root).is_ok());
        assert!(check_inside("socket", &root.join("sessions/a/herdr.sock"), &root).is_ok());
        assert!(check_inside("config", &root.join("config.toml"), &root).is_ok());
    }

    #[test]
    fn rejects_the_root_itself_and_outside_paths() {
        let (base, _) = scratch("outside");
        let root = base.join("herdrd");
        assert!(check_inside("socket", &root, &root).is_err());
        assert!(check_inside("socket", &base.join("herdr/herdr.sock"), &root).is_err());
        assert!(check_inside("socket", &base.join("herdrd-other/herdr.sock"), &root).is_err());
        assert!(check_inside("socket", &base.join("elsewhere.sock"), &root).is_err());
    }

    #[test]
    fn rejects_dotdot_escapes() {
        let (base, _) = scratch("dotdot");
        let root = base.join("herdrd");
        assert!(check_inside("socket", &root.join("../herdr/herdr.sock"), &root).is_err());
        assert!(check_inside(
            "socket",
            &root.join("missing/../../herdr/herdr.sock"),
            &root
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escapes() {
        let (base, _) = scratch("symlink");
        let root = base.join("herdrd");
        std::os::unix::fs::symlink(base.join("herdr"), root.join("link")).unwrap();
        assert!(check_inside("socket", &root.join("link/herdr.sock"), &root).is_err());
        std::os::unix::fs::symlink(base.join("herdr/herdr.sock"), root.join("dangling")).unwrap();
        assert!(check_inside("socket", &root.join("dangling"), &root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_root_redirected_to_the_official_install() {
        let (base, _) = scratch("rootlink");
        let alias = base.join("symlinked-herdrd");
        std::os::unix::fs::symlink(base.join("herdr"), &alias).unwrap();
        assert!(check_inside("socket", &alias.join("herdr.sock"), &alias).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_case_variants_of_foreign_paths() {
        let (base, _) = scratch("case");
        let root = base.join("herdrd");
        assert!(check_inside("socket", &base.join("HERDR/herdr.sock"), &root).is_err());
    }
}
