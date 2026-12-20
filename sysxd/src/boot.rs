//! Boot sequence for sysxd - implements 04/17 ordering
//!
//! 0. **Early:** synchronous `proc` / `sysfs` / `cgroup2` mounts (`04` — PID 1 sovereignty)
//! 1. Watchdog open (when present)
//! 2. core.bin sealed cast within 10ms (`17` §4, `12` §2.2)
//! 3. Control socket bind + chown with admin_gid from core.bin

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Instant;

use log::{info, warn};
use nix::fcntl::{open, OFlag};
use nix::mount::{mount, MsFlags};
use nix::sys::stat::Mode;
use nix::unistd::{chown, Gid};
use sysx_ipc::{decode_core_bin, SysxCoreBin, CORE_BIN_SIZE};
use sysx_runtime::RuntimeContext;

use crate::SysXError;

/// Artifacts produced by [`initialize`]: bound listener + decoded sealed core (`17`, `12` §2.2).
pub struct BootState {
    pub listener: UnixListener,
    pub core: SysxCoreBin,
}

const WATCHDOG_PATH: &str = "/dev/watchdog";
const CORE_BIN_PATH: &str = "/etc/sysx/core.bin";
pub const CONTROL_SOCKET_PATH: &str = "/run/sysx/control.sock";

/// Synchronous VFS setup for PID 1 **before** watchdog / `core.bin` (`04` §1). Panic on failure is enforced by caller.
pub fn mount_pid1_essential() -> Result<(), SysXError> {
    info!("mount_pid1_essential: proc, sysfs, cgroup2 (04 §1)");

    let proc_ok = Path::new("/proc/self").exists();
    if !proc_ok {
        let _ = fs::create_dir_all("/proc");
        mount(
            Some("proc"),
            "/proc",
            Some("proc"),
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
            None::<&str>,
        )
        .map_err(|e| SysXError::Boot(format!("mount proc: {}", e)))?;
        info!("mounted proc on /proc");
    } else {
        info!("proc already present at /proc — skip mount");
    }

    let sys_ok = Path::new("/sys/kernel").exists();
    if !sys_ok {
        let _ = fs::create_dir_all("/sys");
        mount(
            Some("sysfs"),
            "/sys",
            Some("sysfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
            None::<&str>,
        )
        .map_err(|e| SysXError::Boot(format!("mount sysfs: {}", e)))?;
        info!("mounted sysfs on /sys");
    } else {
        info!("sysfs already present — skip mount");
    }

    let cg = Path::new("/sys/fs/cgroup");
    let _ = fs::create_dir_all(cg);
    if !cg.join("cgroup.controllers").exists() {
        mount(
            Some("cgroup2"),
            "/sys/fs/cgroup",
            Some("cgroup2"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
            None::<&str>,
        )
        .map_err(|e| SysXError::Boot(format!("mount cgroup2: {}", e)))?;
        info!("mounted cgroup2 on /sys/fs/cgroup");
    } else {
        info!("cgroup2 hierarchy already present — skip mount");
    }

    Ok(())
}

/// Best-effort cgroup v2 self-delegation before any service is spawned.
pub fn delegate_cgroup_slice(rt: &RuntimeContext) {
    let root = &rt.cgroup_root;
    let controllers = match fs::read_to_string(root.join("cgroup.controllers")) {
        Ok(controllers) => controllers,
        Err(err) => {
            info!("cgroup delegation unavailable at {}: {}", root.display(), err);
            return;
        }
    };
    let enabled: Vec<_> = ["cpu", "memory", "pids"]
        .into_iter()
        .filter(|controller| controllers.split_whitespace().any(|item| item == *controller))
        .map(|controller| format!("+{}", controller))
        .collect();
    if enabled.is_empty() {
        info!("no supported cgroup controllers available at {}", root.display());
        return;
    }

    let init = root.join("init");
    let slice = root.join(&rt.service_slice);
    for dir in [&init, &slice] {
        if let Err(err) = fs::create_dir_all(dir) {
            warn!("cgroup delegation: create {}: {}", dir.display(), err);
            return;
        }
    }
    let procs = init.join("cgroup.procs");
    if let Err(err) = fs::write(&procs, format!("{}\n", std::process::id())) {
        warn!("cgroup delegation: write {}: {}", procs.display(), err);
    }
    let request = format!("{}\n", enabled.join(" "));
    for path in [root.join("cgroup.subtree_control"), slice.join("cgroup.subtree_control")] {
        if let Err(err) = fs::write(&path, &request) {
            warn!("cgroup delegation: write {}: {}", path.display(), err);
        }
    }
}

/// Initialize boot sequence per spec order 04/17. Returns bound control socket + decoded `core.bin`.
pub fn initialize(_start: &Instant) -> Result<BootState, SysXError> {
    info!("Starting boot sequence (watchdog → core.bin → socket)");

    // Step 1: Watchdog (when present) - must be before core.bin per 17 and 04
    if Path::new(WATCHDOG_PATH).exists() {
        match open(WATCHDOG_PATH, OFlag::O_WRONLY, Mode::empty()) {
            Ok(fd) => {
                info!("Watchdog opened successfully (fd={})", fd);
            }
            Err(e) => {
                warn!("Watchdog open failed (non-fatal if not required): {}", e);
            }
        }
    } else {
        info!("No watchdog device present - skipping");
    }

    // Step 2: Sealed core.bin cast - must complete within 10ms window
    let core_start = Instant::now();
    let core = load_core_bin()?;
    let core_duration = core_start.elapsed();

    if core_duration.as_millis() > 10 {
        return Err(SysXError::Boot(format!(
            "core.bin cast took {}ms (exceeded 10ms window)",
            core_duration.as_millis()
        )));
    }

    info!(
        "core.bin cast completed in {}ms (admin_gid={}, max_cgroups={}, epoll_timeout_ms={})",
        core_duration.as_millis(),
        core.admin_gid,
        core.max_cgroups,
        core.epoll_timeout_ms
    );

    // Step 3: Control socket bind + chown (admin_gid from core.bin)
    let listener = setup_control_socket(&core)?;

    info!("Boot sequence complete");
    Ok(BootState { listener, core })
}

/// Load sealed core.bin artifact — exact `CORE_BIN_SIZE` bytes, `17` §4 magic/version.
fn load_core_bin() -> Result<SysxCoreBin, SysXError> {
    let path = std::env::var_os("SYSX_CORE_BIN").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CORE_BIN_PATH));
    if !path.exists() {
        return Err(SysXError::Boot(format!("{} not found", path.display())));
    }

    let data = fs::read(&path)
        .map_err(|e| SysXError::Boot(format!("Failed to read core.bin: {}", e)))?;

    if data.len() != CORE_BIN_SIZE {
        return Err(SysXError::Boot(format!(
            "core.bin must be exactly {} bytes ({}), got {}",
            CORE_BIN_SIZE,
            path.display(),
            data.len()
        )));
    }

    let core = decode_core_bin(&data).map_err(|e| SysXError::Boot(format!("{}", e)))?;
    info!("Loaded core.bin ({} bytes)", data.len());
    Ok(core)
}

/// Bind Unix domain socket for control plane; chown to `admin_gid` when possible.
fn setup_control_socket(core: &SysxCoreBin) -> Result<UnixListener, SysXError> {
    let admin_gid = core.admin_gid;
    info!("Using admin_gid={} from core.bin", admin_gid);

    let socket_path = std::env::var_os("SYSX_SOCKET").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(CONTROL_SOCKET_PATH));
    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| {
            SysXError::Boot(format!("create_dir {}: {}", parent.display(), e))
        })?;
    }

    if socket_path.exists() {
        fs::remove_file(&socket_path).map_err(|e| {
            SysXError::Boot(format!("remove stale socket {}: {}", socket_path.display(), e))
        })?;
    }

    let listener = UnixListener::bind(&socket_path).map_err(|e| {
        SysXError::Boot(format!("bind {}: {}", socket_path.display(), e))
    })?;

    if let Ok(meta) = fs::metadata(&socket_path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o660);
        if let Err(e) = fs::set_permissions(&socket_path, perms) {
            warn!("chmod control socket: {}", e);
        }
    }

    if let Err(e) = chown(
        &socket_path,
        None,
        Some(Gid::from_raw(admin_gid as libc::gid_t)),
    ) {
        warn!(
            "chown {} to gid {} failed (non-root in dev VM is OK): {}",
            socket_path.display(), admin_gid, e
        );
    } else {
        info!("chown control socket to gid {}", admin_gid);
    }

    use std::os::unix::io::AsRawFd;
    info!(
        "Control socket listening at {} (fd={})",
        socket_path.display(),
        listener.as_raw_fd()
    );

    Ok(listener)
}
