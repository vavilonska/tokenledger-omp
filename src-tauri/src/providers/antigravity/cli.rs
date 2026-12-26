use std::path::Path;

use super::mapper::QuotaReport;

#[derive(Debug, thiserror::Error)]
pub(super) enum CliError {
    #[cfg_attr(
        windows,
        error("agy.exe was not found in a supported Windows installation or app data directory")
    )]
    #[cfg_attr(
        not(windows),
        error("automatic agy /usage is only supported on Windows; use a statusline snapshot")
    )]
    Unavailable,
    #[cfg(windows)]
    #[error(
        "ANTIGRAVITY_CLI_PATH must point to an existing local absolute agy.exe path without links"
    )]
    InvalidOverride,
    #[cfg(windows)]
    #[error("managed Antigravity policy or gateway is configured, or could not be ruled out")]
    Managed,
    #[cfg(windows)]
    #[error(
        "agy version could not be verified; install stable Google Antigravity CLI 1.1.11 or later"
    )]
    Version,
    #[cfg(windows)]
    #[error("agy --version timed out; refresh again when the system is less busy")]
    VersionTimeout,
    #[cfg(windows)]
    #[error(
        "agy --help could not verify settings flag support; check the official CLI installation"
    )]
    Help,
    #[cfg(windows)]
    #[error("agy --help timed out; refresh again when the system is less busy")]
    HelpTimeout,
    #[cfg(windows)]
    #[error("could not prepare or verify the isolated agy profile and workspace")]
    Isolation,
    #[cfg(windows)]
    #[error("agy /usage failed in the isolated profile; check sign-in and quota access in agy")]
    Usage,
    #[cfg(windows)]
    #[error("agy /usage timed out; check the CLI connection and refresh again")]
    UsageTimeout,
    #[cfg(windows)]
    #[error("agy /usage did not return a usable read-only JSON quota report")]
    InvalidReport,
    #[error("all timed agy /usage quota windows have passed their reset time")]
    ExpiredWindows,
}

pub(super) fn is_available(tool_dir: &Path) -> bool {
    #[cfg(windows)]
    return windows::unmanaged_program_data().is_some() && windows::executable(tool_dir).is_ok();

    #[cfg(not(windows))]
    {
        let _ = tool_dir;
        false
    }
}

pub(super) fn quotas(tool_dir: &Path) -> Result<QuotaReport, CliError> {
    #[cfg(windows)]
    return windows::quotas(tool_dir);

    #[cfg(not(windows))]
    {
        let _ = tool_dir;
        Err(CliError::Unavailable)
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        env,
        ffi::{OsStr, OsString},
        fs::{self, File, Metadata, OpenOptions},
        io::{self, Read, Seek},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
        },
        path::{Component, Path, PathBuf, Prefix},
        process::{Child, Command, ExitStatus, Stdio},
        ptr, thread,
        time::{Duration, Instant},
    };

    use serde::Deserialize;
    use tempfile::TempDir;
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError, ERROR_ENVVAR_NOT_FOUND},
        Storage::FileSystem::{
            GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_READ,
        },
        System::Environment::GetEnvironmentVariableW,
        UI::Shell::{SHGetFolderPathW, CSIDL_COMMON_APPDATA, CSIDL_WINDOWS, SHGFP_TYPE_CURRENT},
    };

    use super::{
        super::mapper::{self, QuotaParseError},
        CliError, QuotaReport,
    };
    use crate::child_process::background_command;

    // Each probe starts a new process, including on a cold or busy system.
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
    const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    const TERMINATION_GRACE: Duration = Duration::from_millis(250);
    const VERSION_LIMIT: u64 = 1024;
    const HELP_LIMIT: u64 = 128 * 1024;
    const USAGE_LIMIT: u64 = 256 * 1024;
    const SETTINGS_LIMIT: u64 = 4096;
    const USAGE_ARGS: &[&str] = &[
        "--disable-slash-commands=false",
        "-p",
        "/usage",
        "--output-format",
        "json",
        "--print-timeout",
        // Let the host classify a timeout before agy can return a generic failure.
        "25s",
    ];
    // Google Cloud documents these variables as enterprise gateway configuration.
    const GATEWAY_ENV: &[&str] = &[
        "AGY_LLM_GATEWAY_URL",
        "AGY_LLM_GATEWAY_API_KEY",
        "AGY_LLM_GATEWAY_WIRE_PROTOCOL",
        "AGY_LLM_GATEWAY_CA_CERT",
        "AGY_LLM_GATEWAY_MODELS",
        "AGY_LLM_GATEWAY_HEADERS",
    ];
    const PROFILE_ENV: &[&str] = &[
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
    ];
    const WORKSPACE_MARKERS: &[&str] = &[".git", ".agents", ".agent", "AGENTS.md", "GEMINI.md"];

    pub(super) fn quotas(tool_dir: &Path) -> Result<QuotaReport, CliError> {
        let program_data = unmanaged_program_data().ok_or(CliError::Managed)?;
        let executable = executable(tool_dir)?;
        let temp_root = env::temp_dir();
        let windows_dir = windows_folder(CSIDL_WINDOWS)
            .filter(|path| local_directory(path))
            .ok_or(CliError::Isolation)?;
        let profile = Profile::new(&temp_root, &windows_dir).ok_or(CliError::Isolation)?;

        let mut version = profile.command(&executable.path, &windows_dir, &program_data);
        version.arg("--version");
        let version = capture(
            version,
            profile.scratch.path(),
            STARTUP_TIMEOUT,
            VERSION_LIMIT,
            None,
        )
        .map_err(|error| command_error(CliError::Version, error))?;
        if !supports_usage(&version) {
            return Err(CliError::Version);
        }
        if !profile.is_isolated() {
            return Err(CliError::Isolation);
        }
        let explicit_settings = supports_explicit_settings(
            profile.command(&executable.path, &windows_dir, &program_data),
            profile.scratch.path(),
        )
        .map_err(|error| command_error(CliError::Help, error))?;
        let program_data = unmanaged_program_data().ok_or(CliError::Managed)?;
        if !profile.is_isolated() {
            return Err(CliError::Isolation);
        }

        // Google documents /usage as an internal command from stable 1.1.11.
        // There is no model, text, login, or real-profile fallback here.
        let usage = profile.usage_command(
            &executable.path,
            &windows_dir,
            &program_data,
            explicit_settings,
        );
        let output = capture(
            usage,
            profile.scratch.path(),
            USAGE_TIMEOUT,
            USAGE_LIMIT,
            None,
        )
        .map_err(|error| command_error(CliError::Usage, error))?;
        mapper::parse_cli_quota_summary(&output).map_err(map_quota_error)
    }

    fn command_error(failure: CliError, error: io::Error) -> CliError {
        match (failure, error.kind()) {
            (CliError::Version, io::ErrorKind::TimedOut) => CliError::VersionTimeout,
            (CliError::Help, io::ErrorKind::TimedOut) => CliError::HelpTimeout,
            (CliError::Usage, io::ErrorKind::TimedOut) => CliError::UsageTimeout,
            (CliError::Usage, io::ErrorKind::InvalidData) => CliError::InvalidReport,
            (failure, _) => failure,
        }
    }

    fn map_quota_error(error: QuotaParseError) -> CliError {
        match error {
            QuotaParseError::Invalid => CliError::InvalidReport,
            QuotaParseError::Expired => CliError::ExpiredWindows,
        }
    }

    pub(super) struct Executable {
        path: PathBuf,
        // Keep the same local image pinned across version and quota invocations.
        _image: File,
    }

    pub(super) fn executable(tool_dir: &Path) -> Result<Executable, CliError> {
        let configured = env::var_os("ANTIGRAVITY_CLI_PATH");
        let local_app_data = env::var_os("LOCALAPPDATA");
        select_executable(
            configured.as_deref().map(Path::new),
            local_app_data.as_deref().map(Path::new),
            tool_dir,
        )
    }

    fn select_executable(
        configured: Option<&Path>,
        local_app_data: Option<&Path>,
        tool_dir: &Path,
    ) -> Result<Executable, CliError> {
        // The approved locations and explicit override are a provenance contract,
        // not a signature check. Only install the official Google binary there.
        if let Some(path) = configured {
            return local_executable(path).ok_or(CliError::InvalidOverride);
        }
        local_app_data
            .and_then(|root| local_executable(&root.join("agy/bin/agy.exe")))
            .or_else(|| local_executable(&tool_dir.join("agy.exe")))
            .ok_or(CliError::Unavailable)
    }

    fn local_executable(path: &Path) -> Option<Executable> {
        if !path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("agy.exe"))
            || !local_absolute(path)
            || !local_directory(path.parent()?)
        {
            return None;
        }
        let image = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        if !plain_file(&image.metadata().ok()?) {
            return None;
        }
        let path = path.canonicalize().ok()?;
        if !local_absolute(&path) || !local_directory(path.parent()?) {
            return None;
        }
        path.to_str()?; // The shared background command API accepts UTF-8 paths.
        Some(Executable {
            path,
            _image: image,
        })
    }

    fn local_absolute(path: &Path) -> bool {
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return false;
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            return false;
        };
        if parts.next() != Some(Component::RootDir)
            || !parts.all(|part| match part {
                Component::Normal(name) => valid_component(name),
                _ => false,
            })
        {
            return false;
        }
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        const DRIVE_FIXED: u32 = 3;
        // SAFETY: root is a NUL-terminated drive root.
        unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
    }

    fn valid_component(name: &OsStr) -> bool {
        let mut last = 0;
        for unit in name.encode_wide() {
            if unit < 32
                || b":\"<>|?*/\\"
                    .iter()
                    .any(|&reserved| u16::from(reserved) == unit)
            {
                return false;
            }
            last = unit;
        }
        last != 0 && last != u16::from(b'.') && last != u16::from(b' ')
    }

    fn local_directory(path: &Path) -> bool {
        if !local_absolute(path) {
            return false;
        }
        // Inspect parents before their children. A rejected reparse directory
        // must not already have redirected the metadata lookup for a child.
        let ancestors: Vec<_> = path.ancestors().collect();
        ancestors.into_iter().rev().all(|entry| {
            fs::symlink_metadata(entry).is_ok_and(|metadata| {
                metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            })
        })
    }

    fn plain_file(metadata: &Metadata) -> bool {
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }

    fn absent(path: &Path) -> bool {
        matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
    }

    fn environment_is_absent(name: &str) -> bool {
        let mut wide = [0; 32];
        if name.len() >= wide.len() {
            return false;
        }
        for (out, unit) in wide.iter_mut().zip(name.encode_utf16()) {
            *out = unit;
        }
        // SAFETY: name is NUL-terminated. With no output buffer the API returns
        // only a length/error; we never retrieve a gateway credential value.
        unsafe {
            SetLastError(0);
            GetEnvironmentVariableW(wide.as_ptr(), ptr::null_mut(), 0) == 0
                && GetLastError() == ERROR_ENVVAR_NOT_FOUND
        }
    }

    fn windows_folder(id: u32) -> Option<PathBuf> {
        // SHGetFolderPathW is a wrapper around the known-folder API. This form
        // writes to a caller-owned MAX_PATH buffer and never creates directories.
        let mut buffer = [0; 260];
        // SAFETY: buffer is writable and at least MAX_PATH UTF-16 units long.
        let result = unsafe {
            SHGetFolderPathW(
                ptr::null_mut(),
                id as i32,
                ptr::null_mut(),
                SHGFP_TYPE_CURRENT as u32,
                buffer.as_mut_ptr(),
            )
        };
        let end = buffer.iter().position(|&unit| unit == 0)?;
        (result == 0 && end != 0).then(|| PathBuf::from(OsString::from_wide(&buffer[..end])))
    }

    pub(super) fn unmanaged_program_data() -> Option<PathBuf> {
        if !GATEWAY_ENV.iter().all(|name| environment_is_absent(name)) {
            return None;
        }
        let known = windows_folder(CSIDL_COMMON_APPDATA)?;
        // Check the Windows known folder as well as any ambient override; only
        // pass the verified known folder to agy. Never open the admin file.
        if !unmanaged_at(&known)
            || !env::var_os("ProgramData")
                .as_deref()
                .is_none_or(|root| unmanaged_at(Path::new(root)))
        {
            return None;
        }
        Some(known)
    }

    fn unmanaged_at(program_data: &Path) -> bool {
        if !local_directory(program_data) {
            return false;
        }
        let base = program_data.join("Antigravity");
        absent(&base) || (local_directory(&base) && absent(&base.join("admin_settings.json")))
    }

    fn supports_usage(stdout: &[u8]) -> bool {
        let Ok(version) = std::str::from_utf8(stdout) else {
            return false;
        };
        let version = version.trim_matches(|c: char| c.is_ascii_whitespace());
        let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
        let mut component = || {
            let part = parts.next()?;
            if part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            part.parse::<u32>().ok()
        };
        match (component(), component(), component()) {
            (Some(major), Some(minor), Some(patch)) => {
                parts.next().is_none() && (major, minor, patch) >= (1, 1, 11)
            }
            _ => false,
        }
    }

    fn supports_explicit_settings(mut command: Command, scratch: &Path) -> io::Result<bool> {
        let mut stderr = tempfile::tempfile_in(scratch)?;
        command.arg("--help");
        let stdout = capture(command, scratch, STARTUP_TIMEOUT, HELP_LIMIT, Some(&stderr))?;
        if advertises_settings(&stdout) {
            return Ok(true);
        }
        stderr.rewind()?;
        Ok(advertises_settings(&read_bounded(stderr, HELP_LIMIT)?))
    }

    fn advertises_settings(help: &[u8]) -> bool {
        help.split(|&byte| byte == b'\n').any(|line| {
            let mut fields = line
                .split(|byte| byte.is_ascii_whitespace())
                .filter(|field| !field.is_empty());
            let flag = match fields.next() {
                Some([b'-', short, b',', rest @ ..]) if short.is_ascii_alphanumeric() => {
                    if rest.is_empty() {
                        fields.next()
                    } else {
                        Some(rest)
                    }
                }
                first => first,
            };
            flag.is_some_and(|flag| flag == b"--settings" || flag.starts_with(b"--settings="))
        })
    }

    struct Profile {
        scratch: TempDir,
        home: PathBuf,
        cwd: PathBuf,
        settings: PathBuf,
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            // The normal workspace is already owned by scratch.
            if !self.cwd.starts_with(self.scratch.path()) {
                let _ = fs::remove_dir_all(&self.cwd);
            }
        }
    }

    impl Profile {
        fn new(temp_root: &Path, windows_dir: &Path) -> Option<Self> {
            if !local_directory(temp_root) {
                return None;
            }
            let scratch = tempfile::Builder::new()
                .prefix("tokenledger-agy-")
                .rand_bytes(16)
                .tempdir_in(temp_root)
                .ok()?;
            let home = scratch.path().join("profile");
            let config = home.join(".gemini/antigravity-cli");
            fs::create_dir_all(&config).ok()?;
            let settings = config.join("settings.json");
            // agy may normalize settings at startup. All writes here target the
            // fresh profile, never a user's settings or credentials.
            fs::write(
                &settings,
                br#"{"disableSlashCommands":false,"useG1Credits":false}"#,
            )
            .ok()?;
            // A user-level .agents directory also covers %TEMP%. Relocate
            // only the empty working directory, never settings or reports.
            let cwd = if marker_free(temp_root) {
                let cwd = scratch.path().join("workspace");
                fs::create_dir(&cwd).ok()?;
                cwd
            } else {
                let base = windows_dir.join("Temp");
                if !local_directory(&base) || !marker_free(&base) {
                    return None;
                }
                let cwd = base.join(scratch.path().file_name()?);
                create_private_workspace(&cwd)?;
                cwd
            };
            let profile = Self {
                scratch,
                home,
                cwd,
                settings,
            };
            profile.is_isolated().then_some(profile)
        }

        fn is_isolated(&self) -> bool {
            self.settings.parent().is_some_and(local_directory)
                && [".gemini/AGENTS.md", ".gemini/GEMINI.md", ".antigravity"]
                    .iter()
                    .all(|entry| absent(&self.home.join(entry)))
                && absent_or_empty_directory(&self.home.join(".gemini/config"))
                && absent(&self.home.join("no-browser.exe"))
                && settings_allow_usage(&self.settings)
                && isolated_workspace(&self.cwd)
        }

        fn command(&self, executable: &Path, windows_dir: &Path, program_data: &Path) -> Command {
            let mut command =
                background_command(executable.to_str().expect("validated executable path"));
            command.env_clear().current_dir(&self.cwd);
            for name in PROFILE_ENV {
                command.env(name, &self.home);
            }
            command
                .env("SystemRoot", windows_dir)
                .env("WINDIR", windows_dir)
                .env("ProgramData", program_data)
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .env("BROWSER", self.home.join("no-browser.exe"));
            command
        }

        fn usage_command(
            &self,
            executable: &Path,
            windows_dir: &Path,
            program_data: &Path,
            explicit_settings: bool,
        ) -> Command {
            let mut command = self.command(executable, windows_dir, program_data);
            // If help does not advertise the flag, the validated settings file
            // still lives at the documented location under the disposable home.
            if explicit_settings {
                command.arg("--settings").arg(&self.settings);
            }
            command.args(USAGE_ARGS);
            command
        }
    }

    fn create_private_workspace(path: &Path) -> Option<()> {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::CreateDirectoryW,
        };

        // Windows\Temp can grant other users create access in child folders.
        // Apply a protected owner/system DACL at creation; never adopt an
        // existing directory or expose an interval with inherited permissions.
        let acl = windows_sys::core::w!("D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)");
        let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: both strings are NUL-terminated, and the descriptor allocated
        // by the conversion remains live until CreateDirectoryW returns.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl,
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            ) == 0
            {
                return None;
            }
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let created = CreateDirectoryW(name.as_ptr(), &attributes);
            LocalFree(descriptor);
            (created != 0).then_some(())
        }
    }

    fn marker_free(path: &Path) -> bool {
        path.ancestors().all(|ancestor| {
            WORKSPACE_MARKERS
                .iter()
                .all(|name| absent(&ancestor.join(name)))
        })
    }

    fn isolated_workspace(cwd: &Path) -> bool {
        local_directory(cwd) && marker_free(cwd) && empty_directory(cwd)
    }

    fn empty_directory(path: &Path) -> bool {
        fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
    }

    fn absent_or_empty_directory(path: &Path) -> bool {
        absent(path) || (local_directory(path) && empty_directory(path))
    }

    fn settings_allow_usage(path: &Path) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Settings {
            #[serde(default)]
            disable_slash_commands: bool,
            #[serde(default)]
            use_g1_credits: bool,
        }
        // Only read the settings in the disposable profile; no link targets.
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        else {
            return false;
        };
        if !file.metadata().is_ok_and(|metadata| plain_file(&metadata)) {
            return false;
        }
        let Ok(bytes) = read_bounded(file, SETTINGS_LIMIT) else {
            return false;
        };
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return false;
        }
        serde_json::from_slice::<Settings>(&bytes)
            .is_ok_and(|settings| !settings.disable_slash_commands && !settings.use_g1_credits)
    }

    fn capture(
        mut command: Command,
        scratch: &Path,
        timeout: Duration,
        limit: u64,
        stderr: Option<&File>,
    ) -> io::Result<Vec<u8>> {
        // Private files avoid waiting for pipe EOF from inherited handles.
        // Only inspect stderr for the help probe; never expose raw diagnostics.
        let mut stdout = tempfile::tempfile_in(scratch)?;
        command
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(match stderr {
                Some(file) => Stdio::from(file.try_clone()?),
                None => Stdio::null(),
            });
        let deadline = Instant::now() + timeout;
        let mut child = command.spawn()?;
        drop(command);
        let status = match wait_for_exit(&mut child, deadline, [Some(&stdout), stderr], limit) {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                // TerminateProcess is asynchronous. Do not block indefinitely
                // waiting for process termination (e.g. pending kernel I/O).
                let _ = wait_for_exit(
                    &mut child,
                    Instant::now() + TERMINATION_GRACE,
                    [None; 2],
                    limit,
                );
                return Err(error);
            }
        };
        if !status.success() {
            return Err(io::Error::other("agy exited unsuccessfully"));
        }
        stdout.rewind()?;
        read_bounded(stdout, limit)
    }

    fn wait_for_exit(
        child: &mut Child,
        deadline: Instant,
        outputs: [Option<&File>; 2],
        limit: u64,
    ) -> io::Result<ExitStatus> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "agy timed out"));
            }
            for file in outputs.iter().flatten() {
                if file.metadata()?.len() > limit {
                    return Err(output_too_large());
                }
            }
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }

    fn read_bounded(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        reader.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(output_too_large());
        }
        Ok(bytes)
    }

    fn output_too_large() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "agy output exceeded its limit")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stable_versions_with_headless_usage_only() {
            for version in ["1.1.11\r\n", "1.5.18", "v2.0.0"] {
                assert!(supports_usage(version.as_bytes()), "{version}");
            }
            for version in [
                "1.1.10",
                "0.9.99",
                "1.1.11-dev",
                "1.1.11+test",
                "1.1",
                "1.1.011",
                "1.1.11.0",
                "version 1.5.18",
                "1.5.18\nwarning",
                "1..11",
                "4294967296.1.11",
            ] {
                assert!(!supports_usage(version.as_bytes()), "{version}");
            }
            assert!(!supports_usage(b"1.1.11\xff"));
        }

        #[test]
        fn recognizes_settings_only_in_a_help_flag_declaration() {
            for help in [
                "Usage: agy\r\n  --settings string  Settings for this run\r\n",
                "\t-s, --settings=<path>   Settings file\n",
                "  -s,--settings <path>\n",
            ] {
                assert!(advertises_settings(help.as_bytes()), "{help}");
            }
            for help in [
                "Error: unknown flag --settings",
                "  --settings-other  Other settings\n",
                "  --config  Similar to --settings\n",
                "  -x, --settings-backup  Back up settings\n",
            ] {
                assert!(!advertises_settings(help.as_bytes()), "{help}");
            }
        }

        #[test]
        fn selects_only_known_locations_or_exclusive_exe_override() {
            let root = tempfile::tempdir().unwrap();
            let local = root.path().join("local");
            let tools = root.path().join("tools");
            let installer = local.join("agy/bin/agy.exe");
            let fallback = tools.join("agy.exe");
            let override_path = root.path().join("custom/agy.EXE");
            fs::create_dir_all(installer.parent().unwrap()).unwrap();
            fs::create_dir(&tools).unwrap();
            fs::create_dir(override_path.parent().unwrap()).unwrap();
            for path in [&installer, &fallback, &override_path] {
                fs::write(path, []).unwrap();
            }
            let choose = |configured| {
                select_executable(configured, Some(&local), &tools)
                    .map(|executable| executable.path)
            };
            assert_eq!(choose(None).unwrap(), installer.canonicalize().unwrap());
            assert_eq!(
                choose(Some(&override_path)).unwrap(),
                override_path.canonicalize().unwrap()
            );
            let missing = root.path().join("missing/agy.exe");
            assert!(matches!(
                choose(Some(&missing)),
                Err(CliError::InvalidOverride)
            ));
            let unexpected_name = root.path().join("renamed.exe");
            fs::write(&unexpected_name, []).unwrap();
            assert!(matches!(
                choose(Some(&unexpected_name)),
                Err(CliError::InvalidOverride)
            ));
            for path in [
                "",
                "agy.exe",
                "C:agy.exe",
                r"\agy.exe",
                r"\\server\share\agy.exe",
                r"\\?\UNC\server\share\agy.exe",
                r"\\.\C:\agy.exe",
                r"C:\agy.cmd",
                r"C:\agy.exe:ads.exe",
                r"C:\a\..\agy.exe",
                r"C:\agy.exe.",
                r"C:\agy.exe ",
            ] {
                assert!(
                    matches!(
                        choose(Some(Path::new(path))),
                        Err(CliError::InvalidOverride)
                    ),
                    "{path}"
                );
            }
            fs::remove_file(&installer).unwrap();
            assert_eq!(choose(None).unwrap(), fallback.canonicalize().unwrap());
            fs::remove_file(&fallback).unwrap();
            assert!(matches!(choose(None), Err(CliError::Unavailable)));
        }

        #[test]
        fn managed_or_unverifiable_paths_fail_closed() {
            let root = tempfile::tempdir().unwrap();
            assert!(unmanaged_at(root.path()));
            assert!(!unmanaged_at(&root.path().join("missing")));
            let admin = root.path().join("Antigravity");
            fs::create_dir(&admin).unwrap();
            assert!(unmanaged_at(root.path()));
            let policy = admin.join("admin_settings.json");
            fs::write(&policy, []).unwrap();
            assert!(!unmanaged_at(root.path()));
            fs::remove_file(&policy).unwrap();
            fs::create_dir(&policy).unwrap();
            assert!(!unmanaged_at(root.path()));
            fs::remove_dir(&policy).unwrap();
            fs::remove_dir(&admin).unwrap();
            fs::write(&admin, []).unwrap();
            assert!(!unmanaged_at(root.path()));
        }

        #[test]
        fn command_has_only_fixed_args_and_isolated_environment() {
            let root = tempfile::tempdir().unwrap();
            let windows = windows_folder(CSIDL_WINDOWS).unwrap();
            let profile = Profile::new(root.path(), &windows).unwrap();
            let executable = root.path().join("agy.exe");
            let command = profile.usage_command(&executable, root.path(), root.path(), false);
            assert_eq!(command.get_program(), executable.as_os_str());
            assert_eq!(command.get_current_dir(), Some(profile.cwd.as_path()));
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [
                    "--disable-slash-commands=false",
                    "-p",
                    "/usage",
                    "--output-format",
                    "json",
                    "--print-timeout",
                    "25s",
                ]
                .map(OsStr::new)
            );
            let explicit = profile.usage_command(&executable, root.path(), root.path(), true);
            assert_eq!(
                explicit.get_args().collect::<Vec<_>>(),
                [OsStr::new("--settings"), profile.settings.as_os_str()]
                    .into_iter()
                    .chain(command.get_args())
                    .collect::<Vec<_>>()
            );
            assert_eq!(command.get_envs().count(), PROFILE_ENV.len() + 5);
            for (key, value) in command.get_envs() {
                let value = value.unwrap();
                match key.to_str().unwrap() {
                    name if PROFILE_ENV.contains(&name) => {
                        assert_eq!(value, profile.home.as_os_str());
                    }
                    "SystemRoot" | "WINDIR" | "ProgramData" => {
                        assert_eq!(value, root.path().as_os_str());
                    }
                    "BROWSER" => assert_eq!(Path::new(value), profile.home.join("no-browser.exe")),
                    "AGY_CLI_DISABLE_AUTO_UPDATE" => assert_eq!(value, OsStr::new("true")),
                    name => panic!("unexpected child environment variable {name}"),
                }
            }
        }

        #[test]
        fn marked_temp_ancestors_relocate_only_the_workspace() {
            let root = tempfile::tempdir().unwrap();
            let marker = root.path().join(".agents");
            fs::create_dir(&marker).unwrap();
            let windows = windows_folder(CSIDL_WINDOWS).unwrap();
            let profile = Profile::new(root.path(), &windows).unwrap();
            assert!(profile.is_isolated());
            assert!(profile.home.starts_with(root.path()));
            assert!(profile.settings.starts_with(&profile.home));
            assert!(profile.cwd.starts_with(windows.join("Temp")));
            let cwd = profile.cwd.clone();
            assert!(create_private_workspace(&cwd).is_none());
            drop(profile);
            assert!(absent(&cwd));
            assert!(marker.is_dir());

            // A blocked alternate root cannot be used to bypass isolation.
            fs::create_dir(root.path().join("Temp")).unwrap();
            assert!(Profile::new(root.path(), root.path()).is_none());
        }

        #[test]
        fn workspace_and_profile_reject_unsafe_startup_state() {
            let root = tempfile::tempdir().unwrap();
            let windows = windows_folder(CSIDL_WINDOWS).unwrap();
            let profile = Profile::new(root.path(), &windows).unwrap();
            let nested = profile.cwd.join("nested");
            fs::create_dir(&nested).unwrap();
            assert!(isolated_workspace(&nested));
            for marker in WORKSPACE_MARKERS {
                let path = profile.cwd.join(marker);
                fs::write(&path, []).unwrap();
                assert!(!isolated_workspace(&nested), "{marker}");
                fs::remove_file(path).unwrap();
            }
            fs::remove_dir(&nested).unwrap();
            let unexpected = profile.cwd.join("unexpected");
            fs::create_dir(&unexpected).unwrap();
            assert!(!profile.is_isolated());
            fs::remove_dir(unexpected).unwrap();
            let global_config = profile.home.join(".gemini/config");
            fs::create_dir(&global_config).unwrap();
            assert!(profile.is_isolated());
            fs::write(global_config.join("hooks.json"), []).unwrap();
            assert!(!profile.is_isolated());
            fs::remove_dir_all(global_config).unwrap();
            for settings in [
                "{",
                "[]",
                "[false,false]",
                r#"{"disableSlashCommands":true}"#,
                r#"{"disableSlashCommands":null}"#,
                r#"{"disableSlashCommands":"false"}"#,
                r#"{"disableSlashCommands":true,"disableSlashCommands":false}"#,
                r#"{"useG1Credits":true}"#,
                r#"{"unexpected":false}"#,
            ] {
                fs::write(&profile.settings, settings).unwrap();
                assert!(!profile.is_isolated(), "{settings}");
            }
            fs::write(&profile.settings, "{}").unwrap();
            assert!(profile.is_isolated());
            fs::remove_file(&profile.settings).unwrap();
            assert!(!profile.is_isolated());
        }

        #[test]
        fn bounds_output_and_keeps_expiry_distinct_from_invalid() {
            assert_eq!(read_bounded(&b"1234"[..], 4).unwrap(), b"1234");
            assert_eq!(
                read_bounded(&b"12345"[..], 4).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(matches!(
                map_quota_error(QuotaParseError::Invalid),
                CliError::InvalidReport
            ));
            assert!(matches!(
                map_quota_error(QuotaParseError::Expired),
                CliError::ExpiredWindows
            ));
            assert!(matches!(
                command_error(CliError::Usage, output_too_large()),
                CliError::InvalidReport
            ));
        }

        #[test]
        fn timeouts_identify_the_command_without_exposing_diagnostics() {
            for (failure, command) in [
                (CliError::Version, "--version"),
                (CliError::Help, "--help"),
                (CliError::Usage, "/usage"),
            ] {
                let error = io::Error::new(io::ErrorKind::TimedOut, "private diagnostic");
                let message = command_error(failure, error).to_string();
                assert!(message.starts_with(&format!("agy {command} timed out")));
                assert!(!message.contains("private diagnostic"));
            }
            assert!(matches!(
                command_error(CliError::Version, output_too_large()),
                CliError::Version
            ));
            assert!(matches!(
                command_error(CliError::Help, io::Error::other("private diagnostic")),
                CliError::Help
            ));
            assert!(matches!(
                command_error(CliError::Usage, io::Error::other("private diagnostic")),
                CliError::Usage
            ));
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn automatic_cli_is_unavailable_outside_windows() {
        let tool_dir = Path::new("unused");
        assert!(!is_available(tool_dir));
        assert!(matches!(quotas(tool_dir), Err(CliError::Unavailable)));
    }
}
