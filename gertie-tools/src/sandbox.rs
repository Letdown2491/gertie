//! Kernel sandboxing for bash children, via Landlock.
//!
//! Opt-in (`[security] sandbox_bash = true`), default off, the
//! permission gate plus the deny list are the everyday safety net; this
//! adds a kernel-enforced floor for the approved commands that still
//! misbehave (or were approved carelessly).
//!
//! Posture, fail-closed on purpose: read access to the system, write
//! access to the workspace and /tmp only. When the kernel can't enforce
//! (too old, blocked in a container), the spawn **fails**, gertie
//! never runs a sandboxed command unsandboxed just because the sandbox
//! was unavailable. `CompatLevel::HardRequirement` is what makes that
//! guarantee: best-effort would silently downgrade to no sandbox.

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetError, RulesetStatus, path_beneath_rules,
};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

/// System paths the child may read. Everything else is unreadable,
/// including the workspace, which gets explicit write access below.
/// Missing paths are filtered out first: with HardRequirement, a rule
/// for a path that can't be opened is an error, and not every distro
/// has /lib64 or /opt.
const READONLY_PATHS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/dev", "/opt", "/proc", "/sys",
];

/// What a sandboxed command may reach on the network (#148, from #7
/// and #13 by mptfire). Separate from the filesystem half on purpose:
/// with it open, `cargo build` fetches crates and `git push` pushes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Network {
    /// No network rules: the sandbox limits writes only.
    #[default]
    Open,
    /// Landlock ABI v4 (kernel 6.7+) refuses TCP connect and bind,
    /// loopback included. UDP, DNS and ICMP still pass: Landlock can't
    /// express them. Say "TCP closed", never "no network".
    Tcp,
    /// A fresh user and network namespace with only a downed loopback:
    /// no TCP, UDP, DNS, ICMP or raw sockets. Needs unprivileged user
    /// namespaces, not Landlock v4.
    All,
}

impl Network {
    /// `"tcp"`, `"all"`, or `"off"` (also `"open"`, `"none"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "open" | "none" | "" => Some(Network::Open),
            "tcp" => Some(Network::Tcp),
            "all" => Some(Network::All),
            _ => None,
        }
    }
}

pub struct Sandbox {
    /// The workspace gets read *and* write; brief files and tool work
    /// live here.
    root: PathBuf,
    network: Network,
}

impl Sandbox {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            network: Network::Open,
        }
    }

    /// The same sandbox with the network closed as far as `network`
    /// says. Fail-closed like the rest: a kernel that can't enforce it
    /// fails the spawn.
    pub fn with_network(mut self, network: Network) -> Self {
        self.network = network;
        self
    }

    /// Installs the sandbox into a child command via `pre_exec`: the
    /// ruleset is built and enforced in the child, after fork, before
    /// exec, restrictions survive exec, so `sh` and everything it
    /// runs inherits them. Any error aborts the spawn (fail-closed).
    pub fn apply(&self, command: &mut std::process::Command) -> Result<(), String> {
        let root = self.root.clone();
        let network = self.network;
        // Safety: the namespace half is strictly async-signal-safe
        // (unshare, getuid/getgid, open/write/close, a fixed stack
        // buffer, errors as raw errno), because pre_exec runs after
        // fork in a multi-threaded process, where a call that locks or
        // allocates can deadlock the child. The Landlock half keeps the
        // crate's own idiom, as it always has.
        unsafe {
            command.pre_exec(move || {
                if network == Network::All
                    && let Err(errno) = isolate_network_raw()
                {
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
                enforce(root.as_path(), network == Network::Tcp).map_err(std::io::Error::other)
            });
        }
        Ok(())
    }
}

/// Moves the calling (child) process into a fresh user and network
/// namespace, then maps its own uid and gid through so the filesystem
/// keeps working with real ownership. The new namespace has nothing
/// but a downed loopback of its own. Any refusal (user namespaces
/// disabled by a sysctl, a hardened container) comes back as the raw
/// errno and the spawn fails. From #13 by mptfire.
fn isolate_network_raw() -> Result<(), i32> {
    // SAFETY: unshare touches only this (child) process.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
        return Err(errno_or(libc::EPERM));
    }
    // setgroups must be denied before the group map is written.
    write_proc_map(b"/proc/self/setgroups\0", b"deny")?;
    // SAFETY: getgid and getuid can't fail and touch nothing.
    let gid = unsafe { libc::getgid() };
    let uid = unsafe { libc::getuid() };
    let mut line = [0u8; 64];
    write_proc_map(b"/proc/self/gid_map\0", identity_map_line(gid, &mut line))?;
    write_proc_map(b"/proc/self/uid_map\0", identity_map_line(uid, &mut line))?;
    Ok(())
}

fn errno_or(fallback: i32) -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(fallback)
}

/// `<id> <id> 1\n`, an identity mapping, composed in a stack buffer.
fn identity_map_line(id: u32, buf: &mut [u8; 64]) -> &[u8] {
    fn push(buf: &mut [u8; 64], len: &mut usize, mut value: u32) {
        let start = *len;
        loop {
            buf[*len] = b'0' + (value % 10) as u8;
            *len += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        buf[start..*len].reverse();
    }
    let mut len = 0usize;
    push(buf, &mut len, id);
    buf[len] = b' ';
    len += 1;
    push(buf, &mut len, id);
    buf[len] = b' ';
    buf[len + 1] = b'1';
    buf[len + 2] = b'\n';
    &buf[..len + 3]
}

/// open, write and close on a NUL-terminated /proc path: all on POSIX's
/// async-signal-safe list, EINTR retried, errno-only errors.
fn write_proc_map(path: &[u8], payload: &[u8]) -> Result<(), i32> {
    // SAFETY: path is NUL-terminated by every caller.
    let fd = unsafe {
        libc::open(
            path.as_ptr() as *const libc::c_char,
            libc::O_WRONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(errno_or(libc::EPERM));
    }
    let mut written = 0usize;
    while written < payload.len() {
        // SAFETY: the slice outlives the call; fd is ours.
        let n = unsafe {
            libc::write(
                fd,
                payload[written..].as_ptr() as *const libc::c_void,
                payload.len() - written,
            )
        };
        if n < 0 {
            let errno = errno_or(libc::EIO);
            if errno == libc::EINTR {
                continue;
            }
            // SAFETY: fd is ours, closed once.
            unsafe { libc::close(fd) };
            return Err(errno);
        }
        written += n as usize;
    }
    // SAFETY: fd is ours, closed once.
    unsafe { libc::close(fd) };
    Ok(())
}

/// Builds and enforces the ruleset on the calling (child) process;
/// `close_tcp` also handles the network half (ABI v4, kernel 6.7+):
/// handled with no rules, so every TCP connect and bind is refused.
fn enforce(root: &Path, close_tcp: bool) -> Result<(), String> {
    let existing_readonly: Vec<&str> = READONLY_PATHS
        .iter()
        .copied()
        .filter(|path| Path::new(path).exists())
        .collect();
    let write_paths = [root, Path::new("/tmp")];
    let build = || -> Result<_, RulesetError> {
        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))?;
        if close_tcp {
            // Handled, no rules: every connect and bind is refused. A
            // kernel before 6.7 can't, and HardRequirement fails the
            // spawn rather than run it with TCP open.
            ruleset = ruleset.handle_access(AccessNet::from_all(ABI::V4))?;
        }
        ruleset
            .create()?
            .add_rules(path_beneath_rules(
                existing_readonly,
                AccessFs::from_read(ABI::V1),
            ))?
            // Redirects to /dev/null are ordinary shell hygiene.
            .add_rules(path_beneath_rules(
                &["/dev/null"],
                AccessFs::from_write(ABI::V1),
            ))?
            .add_rules(path_beneath_rules(write_paths, AccessFs::from_all(ABI::V1)))?
            .restrict_self()
    };
    let status = build().map_err(|error| format!("landlock: {error}"))?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        // Unreachable under HardRequirement (incompatibilities error
        // out), but the check documents the contract and costs nothing.
        return Err("landlock not fully enforced, refusing to run unsandboxed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `sh -c command` under the sandbox and returns the exit
    /// description. These tests need a Landlock-capable kernel
    /// (≥ 5.13) and a container that passes the syscalls through.
    fn sandboxed(command: &str) -> Result<std::process::Output, String> {
        sandboxed_with(command, Network::Open)
    }

    fn sandboxed_with(command: &str, network: Network) -> Result<std::process::Output, String> {
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c").arg(command).current_dir(tmp.path());
        Sandbox::new(tmp.path().to_path_buf())
            .with_network(network)
            .apply(&mut cmd)?;
        let started = std::time::Instant::now();
        let output = cmd.output().map_err(|error| format!("spawn: {error}"))?;
        // Deadlock tripwire: a pre_exec call that isn't
        // async-signal-safe hangs the spawn; this names it.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the spawn hung: something in pre_exec is not async-signal-safe"
        );
        Ok(output)
    }

    /// A TCP listener this test holds, proven reachable unsandboxed.
    fn tcp_target() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("control connect");
        (listener, port)
    }

    /// #148: network isolation is its own setting. With it off, the
    /// filesystem sandbox leaves the network alone, so builds can fetch.
    #[test]
    fn the_filesystem_sandbox_leaves_the_network_open() {
        let (_listener, port) = tcp_target();
        let Ok(output) = sandboxed(&format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo OPENED"))
        else {
            eprintln!("skipped: sandbox unavailable");
            return;
        };
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("OPENED"),
            "{output:?}"
        );
    }

    /// #148 (from #7 by mptfire): "tcp" refuses a connect, on kernels
    /// that can enforce it (6.7+); elsewhere the spawn fails closed.
    #[test]
    fn tcp_closed_refuses_a_connect() {
        let (_listener, port) = tcp_target();
        let Ok(output) = sandboxed_with(
            &format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo OPENED"),
            Network::Tcp,
        ) else {
            eprintln!("skipped: kernel cannot enforce network rules (fail-closed)");
            return;
        };
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("OPENED"),
            "{output:?}"
        );
        assert!(!output.status.success());
    }

    /// #148 (from #13 by mptfire): "all" closes UDP too, and the
    /// filesystem still works inside the namespace.
    #[test]
    fn all_closed_stops_a_datagram_and_keeps_the_filesystem() {
        use std::time::Duration;
        let listener = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(b"control", ("127.0.0.1", port))
            .unwrap();
        let mut buf = [0u8; 16];
        listener.recv_from(&mut buf).expect("control datagram");
        let Ok(output) = sandboxed_with(
            &format!("ls /usr/bin > out.txt && echo probe > /dev/udp/127.0.0.1/{port}; echo DONE"),
            Network::All,
        ) else {
            eprintln!("skipped: user namespaces unavailable (fail-closed)");
            return;
        };
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("DONE"),
            "{output:?}"
        );
        listener
            .set_read_timeout(Some(Duration::from_millis(700)))
            .unwrap();
        assert!(
            listener.recv_from(&mut buf).is_err(),
            "a datagram escaped the namespace"
        );
    }

    #[test]
    fn an_identity_map_line_is_decimal() {
        let mut buf = [0u8; 64];
        assert_eq!(identity_map_line(1000, &mut buf), b"1000 1000 1\n");
        assert_eq!(identity_map_line(0, &mut buf), b"0 0 1\n");
        assert_eq!(Network::parse("ALL"), Some(Network::All));
        assert_eq!(Network::parse("off"), Some(Network::Open));
        assert_eq!(Network::parse("udp"), None);
    }

    #[test]
    fn sandboxed_children_can_read_the_system_and_write_the_workspace() {
        let output = match sandboxed("ls /usr/bin > out.txt && echo ok") {
            Ok(output) => output,
            // Kernel or container without Landlock: not a failure of
            // the tool, recorded as skipped.
            Err(_) => {
                eprintln!("skipped: sandbox unavailable");
                return;
            }
        };
        assert!(output.status.success(), "{output:?}");
        assert!(std::fs::read_to_string("/dev/null").is_ok()); // sanity on host
    }

    #[test]
    fn sandboxed_children_cannot_write_outside_the_workspace() {
        let output = match sandboxed("echo pwned > /etc/gertie-sandbox-test") {
            Ok(output) => output,
            Err(_) => {
                eprintln!("skipped: sandbox unavailable");
                return;
            }
        };
        // The write itself is EACCES; sh reports failure. The file must
        // not exist.
        assert!(!std::path::Path::new("/etc/gertie-sandbox-test").exists());
        assert!(!output.status.success());
    }
}
