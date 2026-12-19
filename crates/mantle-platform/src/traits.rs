//! OS-agnostic platform profiles, backend traits, service manifest rendering,
//! and fleet build execution routing.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PlatformError;

/// Canonical operating system family targeted or hosted by Mantle.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum TargetOs {
    Linux,
    MacOs,
    Windows,
    FreeBsd,
    Other(String),
}

impl TargetOs {
    /// Parses a Rust `std::env::consts::OS`-style string into a [`TargetOs`].
    #[must_use]
    pub fn from_env_os(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linux" => Self::Linux,
            "macos" | "darwin" => Self::MacOs,
            "windows" => Self::Windows,
            "freebsd" => Self::FreeBsd,
            other => Self::Other(other.to_string()),
        }
    }

    /// Returns the host operating system detected at compile/runtime via `std::env::consts::OS`.
    #[must_use]
    pub fn current() -> Self {
        Self::from_env_os(std::env::consts::OS)
    }

    /// Canonical lowercase identifier for this operating system.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Windows => "windows",
            Self::FreeBsd => "freebsd",
            Self::Other(custom) => custom.as_str(),
        }
    }
}

impl fmt::Display for TargetOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical CPU architecture targeted or hosted by Mantle.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum TargetArch {
    X86_64,
    Aarch64,
    Riscv64,
    Other(String),
}

impl TargetArch {
    /// Parses a Rust `std::env::consts::ARCH`-style string into a [`TargetArch`].
    #[must_use]
    pub fn from_env_arch(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x86_64" | "amd64" => Self::X86_64,
            "aarch64" | "arm64" => Self::Aarch64,
            "riscv64" => Self::Riscv64,
            other => Self::Other(other.to_string()),
        }
    }

    /// Returns the host CPU architecture via `std::env::consts::ARCH`.
    #[must_use]
    pub fn current() -> Self {
        Self::from_env_arch(std::env::consts::ARCH)
    }

    /// Canonical lowercase identifier for this architecture.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Riscv64 => "riscv64",
            Self::Other(custom) => custom.as_str(),
        }
    }
}

impl fmt::Display for TargetArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Sandbox isolation backend available on a host platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum SandboxBackendKind {
    LinuxUserNamespace,
    MacOsSandboxExec,
    MacOsVirtualization,
    WindowsJobObject,
    RemoteIrohOffload,
    HostUnisolated,
}

impl SandboxBackendKind {
    /// Canonical kebab-case identifier used in sandbox profile tags.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxUserNamespace => "linux-user-namespace",
            Self::MacOsSandboxExec => "macos-sandbox-exec",
            Self::MacOsVirtualization => "macos-virtualization",
            Self::WindowsJobObject => "windows-job-object",
            Self::RemoteIrohOffload => "remote-iroh-offload",
            Self::HostUnisolated => "host-unisolated",
        }
    }
}

impl fmt::Display for SandboxBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Virtual store mount / projection backend available on a host platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum VirtualMountBackendKind {
    LinuxFuse3,
    MacOsNfsLoopback,
    WindowsProjFs,
    PortableReflinkMaterializer,
}

impl VirtualMountBackendKind {
    /// Canonical kebab-case identifier for this mount backend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxFuse3 => "linux-fuse3",
            Self::MacOsNfsLoopback => "macos-nfs-loopback",
            Self::WindowsProjFs => "windows-projfs",
            Self::PortableReflinkMaterializer => "portable-reflink-materializer",
        }
    }
}

impl fmt::Display for VirtualMountBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// File change watcher backend available on a host platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum WatcherBackendKind {
    LinuxInotify,
    MacOsFsEvents,
    WindowsReadDirectoryChanges,
    PortableBlake3Poll,
}

impl WatcherBackendKind {
    /// Canonical kebab-case identifier for this watcher backend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxInotify => "linux-inotify",
            Self::MacOsFsEvents => "macos-fsevents",
            Self::WindowsReadDirectoryChanges => "windows-read-directory-changes",
            Self::PortableBlake3Poll => "portable-blake3-poll",
        }
    }
}

impl fmt::Display for WatcherBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// User/system daemon service manager for a host platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum ServiceManagerKind {
    SystemdUser,
    LaunchdUser,
    WindowsService,
    Foreground,
}

impl ServiceManagerKind {
    /// Canonical kebab-case identifier for this service manager.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SystemdUser => "systemd-user",
            Self::LaunchdUser => "launchd-user",
            Self::WindowsService => "windows-service",
            Self::Foreground => "foreground",
        }
    }
}

impl fmt::Display for ServiceManagerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Complete capability and backend profile for a host operating system and architecture.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostPlatformProfile {
    pub os: TargetOs,
    pub arch: TargetArch,
    pub sandbox_backend: SandboxBackendKind,
    pub mount_backend: VirtualMountBackendKind,
    pub watcher_backend: WatcherBackendKind,
    pub service_manager: ServiceManagerKind,
    pub case_sensitive_fs: bool,
    pub supports_local_linux_builds: bool,
}

impl HostPlatformProfile {
    /// Constructs the canonical platform profile for a given `(os, arch)` pair.
    #[must_use]
    pub fn for_target(os: TargetOs, arch: TargetArch) -> Self {
        match &os {
            TargetOs::Linux => Self {
                os,
                arch,
                sandbox_backend: SandboxBackendKind::LinuxUserNamespace,
                mount_backend: VirtualMountBackendKind::LinuxFuse3,
                watcher_backend: WatcherBackendKind::LinuxInotify,
                service_manager: ServiceManagerKind::SystemdUser,
                case_sensitive_fs: true,
                supports_local_linux_builds: true,
            },
            TargetOs::MacOs => Self {
                os,
                arch,
                sandbox_backend: SandboxBackendKind::MacOsSandboxExec,
                mount_backend: VirtualMountBackendKind::MacOsNfsLoopback,
                watcher_backend: WatcherBackendKind::MacOsFsEvents,
                service_manager: ServiceManagerKind::LaunchdUser,
                case_sensitive_fs: false,
                supports_local_linux_builds: false,
            },
            TargetOs::Windows => Self {
                os,
                arch,
                sandbox_backend: SandboxBackendKind::WindowsJobObject,
                mount_backend: VirtualMountBackendKind::WindowsProjFs,
                watcher_backend: WatcherBackendKind::WindowsReadDirectoryChanges,
                service_manager: ServiceManagerKind::WindowsService,
                case_sensitive_fs: false,
                supports_local_linux_builds: false,
            },
            TargetOs::FreeBsd | TargetOs::Other(_) => Self {
                os,
                arch,
                sandbox_backend: SandboxBackendKind::HostUnisolated,
                mount_backend: VirtualMountBackendKind::PortableReflinkMaterializer,
                watcher_backend: WatcherBackendKind::PortableBlake3Poll,
                service_manager: ServiceManagerKind::Foreground,
                case_sensitive_fs: true,
                supports_local_linux_builds: false,
            },
        }
    }

    /// Returns the canonical `<os>-<arch>:<sandbox_backend>` tag suitable for
    /// `SandboxProfileInput` hashing so receipts from different OS/sandbox
    /// backends can never collide.
    #[must_use]
    pub fn platform_sandbox_tag(&self) -> String {
        format!(
            "{}-{}:{}",
            self.os.as_str(),
            self.arch.as_str(),
            self.sandbox_backend.as_str()
        )
    }
}

/// Detects the current host's [`HostPlatformProfile`] using only portable `std` constants.
#[must_use]
pub fn detect_host_platform_profile() -> HostPlatformProfile {
    HostPlatformProfile::for_target(TargetOs::current(), TargetArch::current())
}

/// Request parameters for executing a command inside a platform sandbox.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxExecRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub work_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub allow_network: bool,
}

/// Result returned by a [`PlatformSandboxExecutor`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SandboxExecOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// OS-agnostic file watcher boundary.
pub trait PlatformFileWatcher {
    fn backend_kind(&self) -> WatcherBackendKind;
    fn watch_root(&mut self, root: &Path) -> Result<(), PlatformError>;
    fn poll_changed_paths(&mut self) -> Result<Vec<String>, PlatformError>;
}

/// OS-agnostic virtual store mount / materialization boundary.
pub trait PlatformVirtualMounter {
    fn backend_kind(&self) -> VirtualMountBackendKind;
    fn mount_tree(&self, source_digest: &str, mount_point: &Path) -> Result<(), PlatformError>;
    fn unmount_tree(&self, mount_point: &Path) -> Result<(), PlatformError>;
}

/// OS-agnostic sandboxed build action executor boundary.
pub trait PlatformSandboxExecutor {
    fn backend_kind(&self) -> SandboxBackendKind;
    fn execute(&self, request: &SandboxExecRequest) -> Result<SandboxExecOutput, PlatformError>;
}

/// OS-agnostic service manifest renderer boundary.
pub trait PlatformServiceRenderer {
    fn service_manager(&self) -> ServiceManagerKind;
    fn render_manifest(&self, service_name: &str, exec_path: &str, args: &[&str]) -> String;
}

/// Renders a valid service definition for the requested [`ServiceManagerKind`]:
/// - [`ServiceManagerKind::SystemdUser`]: Linux `systemd --user` `.service` unit.
/// - [`ServiceManagerKind::LaunchdUser`]: macOS `launchd` `.plist` XML.
/// - [`ServiceManagerKind::WindowsService`]: Windows PowerShell / `sc.exe` service setup script.
/// - [`ServiceManagerKind::Foreground`]: Portable foreground command line.
#[must_use]
pub fn render_service_manifest(
    kind: ServiceManagerKind,
    service_name: &str,
    exec_path: &str,
    args: &[&str],
) -> String {
    match kind {
        ServiceManagerKind::SystemdUser => {
            let mut exec_parts = Vec::with_capacity(1 + args.len());
            exec_parts.push(quote_systemd_arg(exec_path));
            for arg in args {
                exec_parts.push(quote_systemd_arg(arg));
            }
            let exec_start = exec_parts.join(" ");
            format!(
                "[Unit]\n\
                 Description=Mantle {service_name} service\n\
                 After=network-online.target\n\
                 \n\
                 [Service]\n\
                 Type=simple\n\
                 ExecStart={exec_start}\n\
                 Restart=on-failure\n\
                 RestartSec=5\n\
                 \n\
                 [Install]\n\
                 WantedBy=default.target\n"
            )
        }
        ServiceManagerKind::LaunchdUser => {
            let label = xml_escape(&format!("dev.onixresearch.mantle.{service_name}"));
            let mut program_args = String::new();
            program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(exec_path)));
            for arg in args {
                program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
            }
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\">\n\
                 <dict>\n\
                     <key>Label</key>\n\
                     <string>{label}</string>\n\
                     <key>ProgramArguments</key>\n\
                     <array>\n\
                 {program_args}\
                     </array>\n\
                     <key>RunAtLoad</key>\n\
                     <true/>\n\
                     <key>KeepAlive</key>\n\
                     <true/>\n\
                 </dict>\n\
                 </plist>\n"
            )
        }
        ServiceManagerKind::WindowsService => {
            let escaped_name = escape_powershell_double_quoted(service_name);
            let escaped_exec = escape_powershell_double_quoted(exec_path);
            let mut bin_parts = vec![format!("\\\"{escaped_exec}\\\"")];
            for arg in args {
                let escaped_arg = escape_powershell_double_quoted(arg);
                if arg.contains(' ') || arg.contains('\t') {
                    bin_parts.push(format!("\\\"{escaped_arg}\\\""));
                } else {
                    bin_parts.push(escaped_arg);
                }
            }
            let bin_path = bin_parts.join(" ");
            format!(
                "# PowerShell script to register and start the Mantle Windows service\n\
                 $ErrorActionPreference = \"Stop\"\n\
                 $ServiceName = \"{escaped_name}\"\n\
                 sc.exe create \"$ServiceName\" binPath= \"{bin_path}\" start= auto\n\
                 sc.exe description \"$ServiceName\" \"Mantle {escaped_name} service\"\n\
                 sc.exe start \"$ServiceName\"\n"
            )
        }
        ServiceManagerKind::Foreground => {
            let mut parts = Vec::with_capacity(1 + args.len());
            parts.push(exec_path.to_string());
            parts.extend(args.iter().map(|arg| (*arg).to_string()));
            parts.join(" ")
        }
    }
}

fn quote_systemd_arg(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        arg.to_string()
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_powershell_double_quoted(input: &str) -> String {
    input
        .replace('`', "``")
        .replace('"', "`\"")
        .replace('$', "`$")
}

/// Routing decision for executing a target build from a given host platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BuildRouteDecision {
    /// Host OS and architecture match target; execute natively on this machine.
    LocalNative,
    /// Non-Linux host offloading a Linux build to an available Linux peer over Iroh.
    RemoteIrohLinuxPeer,
    /// Host can cross-compile locally for the target without a remote Linux peer.
    CrossCompileLocal,
    /// Non-Linux host requested a Linux build, but no Linux Iroh fleet peer is available.
    BlockedNoLinuxPeer,
}

/// Decides how a build targeting `(target_os, target_arch)` should be executed
/// from `host`.
///
/// macOS and Windows clients transparently offload Linux builds to Iroh fleet
/// peers (`RemoteIrohLinuxPeer`) with zero local VM requirement, and fail closed
/// with `BlockedNoLinuxPeer` when no Linux peer is reachable.
#[must_use]
pub fn route_build_execution(
    host: &HostPlatformProfile,
    target_os: TargetOs,
    target_arch: TargetArch,
    iroh_linux_peers_available: bool,
) -> BuildRouteDecision {
    if host.os == target_os && host.arch == target_arch {
        return BuildRouteDecision::LocalNative;
    }

    if target_os == TargetOs::Linux {
        if host.supports_local_linux_builds {
            return BuildRouteDecision::CrossCompileLocal;
        }
        return if iroh_linux_peers_available {
            BuildRouteDecision::RemoteIrohLinuxPeer
        } else {
            BuildRouteDecision::BlockedNoLinuxPeer
        };
    }

    BuildRouteDecision::CrossCompileLocal
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn host_platform_profiles_and_sandbox_tags_are_distinct() {
        let linux_x86 = HostPlatformProfile::for_target(TargetOs::Linux, TargetArch::X86_64);
        let linux_arm = HostPlatformProfile::for_target(TargetOs::Linux, TargetArch::Aarch64);
        let mac_arm = HostPlatformProfile::for_target(TargetOs::MacOs, TargetArch::Aarch64);
        let win_x86 = HostPlatformProfile::for_target(TargetOs::Windows, TargetArch::X86_64);

        assert_eq!(linux_x86.sandbox_backend, SandboxBackendKind::LinuxUserNamespace);
        assert_eq!(linux_x86.mount_backend, VirtualMountBackendKind::LinuxFuse3);
        assert_eq!(linux_x86.watcher_backend, WatcherBackendKind::LinuxInotify);
        assert_eq!(linux_x86.service_manager, ServiceManagerKind::SystemdUser);
        assert!(linux_x86.case_sensitive_fs);
        assert!(linux_x86.supports_local_linux_builds);

        assert_eq!(mac_arm.sandbox_backend, SandboxBackendKind::MacOsSandboxExec);
        assert_eq!(mac_arm.mount_backend, VirtualMountBackendKind::MacOsNfsLoopback);
        assert_eq!(mac_arm.watcher_backend, WatcherBackendKind::MacOsFsEvents);
        assert_eq!(mac_arm.service_manager, ServiceManagerKind::LaunchdUser);
        assert!(!mac_arm.case_sensitive_fs);
        assert!(!mac_arm.supports_local_linux_builds);

        assert_eq!(win_x86.sandbox_backend, SandboxBackendKind::WindowsJobObject);
        assert_eq!(win_x86.mount_backend, VirtualMountBackendKind::WindowsProjFs);
        assert_eq!(
            win_x86.watcher_backend,
            WatcherBackendKind::WindowsReadDirectoryChanges
        );
        assert_eq!(win_x86.service_manager, ServiceManagerKind::WindowsService);
        assert!(!win_x86.case_sensitive_fs);
        assert!(!win_x86.supports_local_linux_builds);

        let tags: BTreeSet<String> = [&linux_x86, &linux_arm, &mac_arm, &win_x86]
            .into_iter()
            .map(HostPlatformProfile::platform_sandbox_tag)
            .collect();
        assert_eq!(tags.len(), 4);
        assert_eq!(
            linux_x86.platform_sandbox_tag(),
            "linux-x86_64:linux-user-namespace"
        );
        assert_eq!(
            mac_arm.platform_sandbox_tag(),
            "macos-aarch64:macos-sandbox-exec"
        );
        assert_eq!(
            win_x86.platform_sandbox_tag(),
            "windows-x86_64:windows-job-object"
        );

        let detected = detect_host_platform_profile();
        assert!(!detected.platform_sandbox_tag().is_empty());

        let roundtrip: HostPlatformProfile =
            serde_json::from_str(&serde_json::to_string(&mac_arm).unwrap()).unwrap();
        assert_eq!(roundtrip, mac_arm);
    }

    #[test]
    fn render_service_manifests_for_linux_macos_and_windows() {
        let systemd = render_service_manifest(
            ServiceManagerKind::SystemdUser,
            "mesh-daemon",
            "/usr/local/bin/mantle",
            &["mesh", "serve", "--port", "9443"],
        );
        assert!(systemd.contains("[Unit]"));
        assert!(systemd.contains("[Service]"));
        assert!(systemd.contains("ExecStart=/usr/local/bin/mantle mesh serve --port 9443"));
        assert!(systemd.contains("[Install]"));
        assert!(systemd.contains("WantedBy=default.target"));

        let launchd = render_service_manifest(
            ServiceManagerKind::LaunchdUser,
            "mesh-daemon",
            "/opt/homebrew/bin/mantle",
            &["mesh", "serve", "--tag", "a&b"],
        );
        assert!(launchd.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(launchd.contains("<plist version=\"1.0\">"));
        assert!(launchd.contains("<string>dev.onixresearch.mantle.mesh-daemon</string>"));
        assert!(launchd.contains("<string>/opt/homebrew/bin/mantle</string>"));
        assert!(launchd.contains("<string>a&amp;b</string>"));
        assert!(launchd.contains("</plist>"));

        let windows = render_service_manifest(
            ServiceManagerKind::WindowsService,
            "mantle-mesh",
            "C:\\Program Files\\Mantle\\mantle.exe",
            &["mesh", "serve"],
        );
        assert!(windows.contains("sc.exe create"));
        assert!(windows.contains("C:\\Program Files\\Mantle\\mantle.exe"));
        assert!(windows.contains("start= auto"));
        assert!(windows.contains("sc.exe start"));
    }

    #[test]
    fn route_build_execution_offloads_linux_builds_from_macos_and_windows() {
        let linux_x86 = HostPlatformProfile::for_target(TargetOs::Linux, TargetArch::X86_64);
        let mac_arm = HostPlatformProfile::for_target(TargetOs::MacOs, TargetArch::Aarch64);
        let win_x86 = HostPlatformProfile::for_target(TargetOs::Windows, TargetArch::X86_64);

        assert_eq!(
            route_build_execution(&linux_x86, TargetOs::Linux, TargetArch::X86_64, false),
            BuildRouteDecision::LocalNative
        );
        assert_eq!(
            route_build_execution(&linux_x86, TargetOs::Linux, TargetArch::Aarch64, false),
            BuildRouteDecision::CrossCompileLocal
        );
        assert_eq!(
            route_build_execution(&mac_arm, TargetOs::MacOs, TargetArch::Aarch64, false),
            BuildRouteDecision::LocalNative
        );
        assert_eq!(
            route_build_execution(&mac_arm, TargetOs::Linux, TargetArch::X86_64, true),
            BuildRouteDecision::RemoteIrohLinuxPeer
        );
        assert_eq!(
            route_build_execution(&mac_arm, TargetOs::Linux, TargetArch::X86_64, false),
            BuildRouteDecision::BlockedNoLinuxPeer
        );
        assert_eq!(
            route_build_execution(&win_x86, TargetOs::Linux, TargetArch::Aarch64, true),
            BuildRouteDecision::RemoteIrohLinuxPeer
        );
        assert_eq!(
            route_build_execution(&win_x86, TargetOs::Linux, TargetArch::Aarch64, false),
            BuildRouteDecision::BlockedNoLinuxPeer
        );
    }
}
