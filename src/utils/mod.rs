pub mod env;
pub mod escape;
pub mod path;
pub mod process;
pub mod serde;
#[cfg(windows)]
mod which;

use process_control::{ChildExt, Control};
use std::ffi::OsStr;
use std::fmt::Debug;
use std::fs;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::context::Context;
use crate::context::Shell;

pub use self::path::PathExt;
#[cfg(windows)]
pub use self::which::which;
#[cfg(not(windows))]
pub use which::which;

/// Create a `PathBuf` from an absolute path, where the root directory will be mocked in test
#[cfg(not(test))]
#[inline]
#[allow(dead_code)]
pub fn context_path<S: AsRef<OsStr> + ?Sized>(_context: &Context, s: &S) -> PathBuf {
    PathBuf::from(s)
}

/// Create a `PathBuf` from an absolute path, where the root directory will be mocked in test
#[cfg(test)]
#[allow(dead_code)]
pub fn context_path<S: AsRef<OsStr> + ?Sized>(context: &Context, s: &S) -> PathBuf {
    let requested_path = PathBuf::from(s);

    if requested_path.is_absolute() {
        let mut path = PathBuf::from(context.root_dir.path());
        path.extend(requested_path.components().skip(1));
        path
    } else {
        requested_path
    }
}

/// The largest file `read_file` is willing to read.
const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Return the string contents of a file
pub fn read_file<P: AsRef<Path> + Debug>(file_name: P) -> Result<String> {
    log::trace!("Trying to read from {file_name:?}");

    // `O_NONBLOCK` so that the open itself cannot hang
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS.0);
    }
    let file = options.open(file_name.as_ref())?;

    let stat = file.metadata()?;
    if !stat.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("{file_name:?} is not a file"),
        ));
    }
    if stat.len() > MAX_FILE_SIZE {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("{file_name:?} is too large"),
        ));
    }

    // Bound the read as well, so a file that grows once it is open, or one whose
    // reported size is wrong, still cannot be read without limit.
    let mut out = String::new();
    #[allow(clippy::disallowed_methods)]
    let result = file
        .take(MAX_FILE_SIZE + 1)
        .read_to_string(&mut out)
        .and_then(|read| {
            if read as u64 > MAX_FILE_SIZE {
                Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("{file_name:?} is too large"),
                ))
            } else {
                Ok(())
            }
        });

    if result.is_err() {
        log::debug!("Error reading file: {result:?}");
    } else {
        log::trace!("File read successfully");
    }

    result.map(|()| out)
}

/// Write a string to a file
#[cfg(test)]
pub fn write_file<P: AsRef<Path>, S: AsRef<str>>(file_name: P, text: S) -> Result<()> {
    let file_name = file_name.as_ref();
    let text = text.as_ref();

    log::trace!("Trying to write {text:?} to {file_name:?}");
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(file_name)
    {
        Ok(file) => file,
        Err(err) => {
            log::warn!("Error creating file: {err:?}");
            return Err(err);
        }
    };

    match file.write_all(text.as_bytes()) {
        Ok(()) => {
            log::trace!("File {file_name:?} written successfully");
        }
        Err(err) => {
            log::warn!("Error writing to file: {err:?}");
            return Err(err);
        }
    }
    file.sync_all()
}

/// Write contents to a file by first writing to a temporary file
/// and then move it to the target location in place
/// Only overwrites existing files if `force` is true
pub fn write_file_atomic<P: AsRef<Path>, S: AsRef<str>>(
    target_path: P,
    text: S,
    force: bool,
) -> std::result::Result<(), String> {
    let target_path = target_path.as_ref();
    let text = text.as_ref();

    log::trace!("Trying to write {text:?} to {target_path:?}");

    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tempfile::Builder::new();

    // On Unix, the default permissions are too restrictive, so we need to relax them
    // This should be safe because we're creating a temporary file in the same directory
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let permissions = target_path.metadata().as_ref().map_or_else(
            |_| {
                let all_read_write = 0o666;
                std::fs::Permissions::from_mode(all_read_write)
            },
            fs::Metadata::permissions,
        );

        builder.permissions(permissions);
    }

    let Some(parent_dir) = target_path.parent() else {
        return Err(format!(
            "Unable to determine parent directory of {target_path:?}"
        ));
    };

    let mut temp_file = builder
        .tempfile_in(parent_dir)
        .map_err(|e| format!("Error creating temporary file: {e}"))?;

    if let Err(err) = temp_file.write_all(text.as_bytes()) {
        return Err(format!("Error writing to temporary file: {err}"));
    }

    let result = if force {
        temp_file.persist(target_path)
    } else {
        temp_file.persist_noclobber(target_path)
    };

    result.map_err(|e| {
        if !force && e.error.kind() == ErrorKind::AlreadyExists {
            "Error saving file, use --force to overwrite existing configuration file".to_string()
        } else {
            format!("Error moving temporary file to target location: {e}")
        }
    })?;

    log::trace!("File {target_path:?} written successfully");

    Ok(())
}

/// Reads command output from stderr or stdout depending on to which stream program streamed it's output
pub fn get_command_string_output(command: CommandOutput) -> String {
    if command.stdout.is_empty() {
        command.stderr
    } else {
        command.stdout
    }
}

/// Attempt to resolve `binary_name` from and creates a new `Command` pointing at it
/// This allows executing cmd files on Windows and prevents running executable from cwd on Windows
/// This function also initializes std{err,out,in} to protect against processes changing the console mode
pub fn create_command<T: AsRef<OsStr>>(binary_name: T) -> Result<Command> {
    let binary_name = binary_name.as_ref();
    log::trace!("Creating Command for binary {binary_name:?}");

    let full_path = match which(binary_name) {
        Ok(full_path) => {
            log::trace!("Using {full_path:?} as {binary_name:?}");
            full_path
        }
        Err(error) => {
            log::trace!("Unable to find {binary_name:?} in PATH, {error:?}");
            return Err(Error::new(ErrorKind::NotFound, error));
        }
    };

    #[allow(clippy::disallowed_methods)]
    let mut cmd = Command::new(full_path);
    cmd.stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .stdin(Stdio::null());

    Ok(cmd)
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
}

impl PartialEq for CommandOutput {
    fn eq(&self, other: &Self) -> bool {
        self.stdout == other.stdout && self.stderr == other.stderr
    }
}

#[cfg(test)]
pub fn display_command<T: AsRef<OsStr> + Debug, U: AsRef<OsStr> + Debug>(
    cmd: T,
    args: &[U],
) -> String {
    std::iter::once(cmd.as_ref())
        .chain(args.iter().map(AsRef::as_ref))
        .map(|i| i.to_string_lossy().into_owned())
        .collect::<Vec<String>>()
        .join(" ")
}

/// Why a command did not produce any output
#[derive(Debug)]
pub enum CommandError {
    /// The program could not be resolved in `PATH`
    NotFound,
    /// Setting up, starting, or waiting for the command failed
    Io(Error),
    TimedOut,
    /// The command ran but was not successful
    Failed {
        code: Option<i64>,
        stdout: String,
        stderr: String,
    },
    /// The command was successful, but its output is not valid UTF-8
    Decode,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "program not found"),
            Self::Io(error) => write!(f, "{error}"),
            Self::TimedOut => write!(f, "command timed out"),
            Self::Failed { code, stderr, .. } => {
                write!(f, "command failed with exit code {code:?}: {stderr}")
            }
            Self::Decode => write!(f, "command output is not valid UTF-8"),
        }
    }
}

impl std::error::Error for CommandError {}

#[cfg(test)]
pub fn mock_cmd<T: AsRef<OsStr> + Debug, U: AsRef<OsStr> + Debug>(
    cmd: T,
    args: &[U],
) -> Option<Option<CommandOutput>> {
    let command = display_command(&cmd, args);
    let out = match command.as_str() {
        "cc --version" => Some(CommandOutput {
            stdout: String::from(
                "\
FreeBSD clang version 11.0.1 (git@github.com:llvm/llvm-project.git llvmorg-11.0.1-0-g43ff75f2c3fe)
Target: x86_64-unknown-freebsd13.0
Thread model: posix
InstalledDir: /usr/bin",
            ),
            stderr: String::default(),
        }),
        "gcc --version" => Some(CommandOutput {
            stdout: String::from(
                "\
cc (Debian 10.2.1-6) 10.2.1 20210110
Copyright (C) 2020 Free Software Foundation, Inc.
This is free software; see the source for copying conditions.  There is NO
warranty; not even for MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.",
            ),
            stderr: String::default(),
        }),
        "clang --version" => Some(CommandOutput {
            stdout: String::from(
                "\
OpenBSD clang version 11.1.0
Target: amd64-unknown-openbsd7.0
Thread model: posix
InstalledDir: /usr/bin",
            ),
            stderr: String::default(),
        }),
        "c++ --version" => Some(CommandOutput {
            stdout: String::from(
                "\
c++ (GCC) 14.2.1 20240910
Copyright (C) 2024 Free Software Foundation, Inc.
This is free software; see the source for copying conditions.  There is NO
warranty; not even for MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.",
            ),
            stderr: String::default(),
        }),
        "g++ --version" => Some(CommandOutput {
            stdout: String::from(
                "\
g++ (GCC) 14.2.1 20240910
Copyright (C) 2024 Free Software Foundation, Inc.
This is free software; see the source for copying conditions.  There is NO
warranty; not even for MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.",
            ),
            stderr: String::default(),
        }),
        "clang++ --version" => Some(CommandOutput {
            stdout: String::from(
                "\
clang version 19.1.7
Target: x86_64-pc-linux-gnu
Thread model: posix
InstalledDir: /usr/bin",
            ),
            stderr: String::default(),
        }),
        "dummy_command" => Some(CommandOutput {
            stdout: String::from("stdout ok!\n"),
            stderr: String::from("stderr ok!\n"),
        }),
        "go version" => Some(CommandOutput {
            stdout: String::from("go version go1.12.1 linux/amd64\n"),
            stderr: String::default(),
        }),
        s if s.ends_with("java -Xinternalversion") => Some(CommandOutput {
            stdout: String::from(
                "openjdk version \"13.0.2\" 2020-01-14\nOpenJDK Runtime Environment (build 13.0.2+8)\nOpenJDK 64-Bit Server VM (build 13.0.2+8, mixed mode, sharing)",
            ),
            stderr: String::default(),
        }),
        "kotlin -version" => Some(CommandOutput {
            stdout: String::from("Kotlin version 1.4.21-release-411 (JRE 14.0.1+7)\n"),
            stderr: String::default(),
        }),
        "kotlinc -version" => Some(CommandOutput {
            stdout: String::from("info: kotlinc-jvm 1.4.21 (JRE 14.0.1+7)\n"),
            stderr: String::default(),
        }),
        "node --version" => Some(CommandOutput {
            stdout: String::from("v12.0.0\n"),
            stderr: String::default(),
        }),
        "pyenv version-name" => Some(CommandOutput {
            stdout: String::from("system\n"),
            stderr: String::default(),
        }),
        "python --version" => None,
        "python2 --version" => Some(CommandOutput {
            stdout: String::default(),
            stderr: String::from("Python 2.7.17\n"),
        }),
        "python3 --version" => Some(CommandOutput {
            stdout: String::from("Python 3.8.0\n"),
            stderr: String::default(),
        }),
        "zig version" => Some(CommandOutput {
            stdout: String::from("0.6.0\n"),
            stderr: String::default(),
        }),
        "cmake --version" => Some(CommandOutput {
            stdout: String::from(
                "\
cmake version 3.17.3

CMake suite maintained and supported by Kitware (kitware.com/cmake).\n",
            ),
            stderr: String::default(),
        }),
        "dotnet --version" => Some(CommandOutput {
            stdout: String::from("3.1.103"),
            stderr: String::default(),
        }),
        "dotnet --list-sdks" => Some(CommandOutput {
            stdout: String::from("3.1.103 [/usr/share/dotnet/sdk]"),
            stderr: String::default(),
        }),
        _ => return None,
    };
    Some(out)
}

/// Wraps ANSI color escape sequences in the shell-appropriate wrappers.
/// Many shells cannot deal with raw unprintable characters and miscompute the cursor position,
/// leading to strange visual bugs like duplicated/missing chars. This function wraps every
/// control sequence, as a terminal parses it, in shell-specific escapes to avoid these problems.
pub fn wrap_colorseq_for_shell(ansi: String, shell: Shell) -> String {
    let (beg, end) = match shell {
        // \[ and \]
        Shell::Bash => ("\u{5c}\u{5b}", "\u{5c}\u{5d}"),
        // %{ and %}
        Shell::Tcsh | Shell::Zsh => ("\u{25}\u{7b}", "\u{25}\u{7d}"),
        _ => return ansi,
    };

    let printables = anstream::adapter::strip_str(&ansi)
        .map(|printable| (printable.as_ptr().addr() - ansi.as_ptr().addr(), printable));
    let mut wrapped = String::with_capacity(ansi.len());
    let mut drawn = 0;
    // Each printable run after the controls before it, and the controls left.
    for (mut start, mut printable) in printables.chain([(ansi.len(), "")]) {
        // Bash escaping wrote a terminator's backslash as four; all belong to it.
        if shell == Shell::Bash
            && ansi[drawn..start].ends_with("\x1b\\")
            && let Some(rest) = printable.strip_prefix(r"\\\")
        {
            start += printable.len() - rest.len();
            printable = rest;
        }
        let controls = &ansi[drawn..start];
        if !controls.is_empty() {
            wrapped.push_str(beg);
            wrapped.push_str(controls);
            wrapped.push_str(end);
        }
        wrapped.push_str(printable);
        drawn = start + printable.len();
    }
    wrapped
}

#[cfg(test)]
pub fn exec_timeout(cmd: &mut Command, time_limit: Duration) -> Option<CommandOutput> {
    run_command(cmd, None, Some(time_limit), false).ok()
}

/// Run a command to completion, optionally writing `stdin` to it.
/// Invalid UTF-8 in the output of a successful command is an error unless `lossy` is set.
pub fn run_command(
    cmd: &mut Command,
    stdin: Option<&[u8]>,
    time_limit: Option<Duration>,
    lossy: bool,
) -> std::result::Result<CommandOutput, CommandError> {
    let start = Instant::now();
    let program = cmd.get_program().to_owned();
    let io_error = |error| {
        log::info!("Executing command {program:?} failed by: {error:?}");
        CommandError::Io(error)
    };

    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut process = cmd.spawn().map_err(io_error)?;
    let output = std::thread::scope(|scope| {
        if let (Some(input), Some(mut pipe)) = (stdin, process.stdin.take()) {
            let program = &program;
            scope.spawn(move || {
                if let Err(error) = pipe.write_all(input) {
                    log::info!("Failed to write stdin to {program:?}: {error:?}");
                }
            });
        }

        let mut control = process.controlled_with_output();
        if let Some(time_limit) = time_limit {
            control = control.time_limit(time_limit).terminate_for_timeout();
        }
        control.wait().map_err(io_error)
    })?;

    let Some(output) = output else {
        log::warn!("Executing command {program:?} timed out.");
        log::warn!(
            "You can set command_timeout in your config to a higher value to allow longer-running commands to keep executing."
        );
        return Err(CommandError::TimedOut);
    };

    log::trace!(
        "stdout: {:?}, stderr: {:?}, exit code: \"{:?}\", took {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        output.status.code(),
        start.elapsed()
    );

    if !output.status.success() {
        return Err(CommandError::Failed {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    let decode = |bytes: Vec<u8>| {
        if lossy {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        String::from_utf8(bytes).map_err(|error| {
            log::warn!("Unable to decode output of {program:?}: {error:?}");
            CommandError::Decode
        })
    };

    Ok(CommandOutput {
        stdout: decode(output.stdout)?,
        stderr: decode(output.stderr)?,
    })
}

// Render the time into a nice human-readable string
pub fn render_time(raw_millis: u128, show_millis: bool) -> String {
    // Fast returns for zero cases to render something
    let mut out = String::new();
    match (raw_millis, show_millis) {
        (0, true) | (0..=999, false) => return out,
        _ => (),
    }

    // Calculate a simple breakdown into days/hours/minutes/seconds/milliseconds
    let (millis, raw_seconds) = (raw_millis % 1000, raw_millis / 1000);
    let (seconds, raw_minutes) = (raw_seconds % 60, raw_seconds / 60);
    let (minutes, raw_hours) = (raw_minutes % 60, raw_minutes / 60);
    let (hours, days) = (raw_hours % 24, raw_hours / 24);

    let mut started = false;

    let components = [
        (days, false),
        (hours, true),
        (minutes, true),
        (seconds, true),
    ];

    for (value, pad) in components {
        if value != 0 || started {
            if started {
                out.push(':');
            }
            if pad {
                out.push_str(&format!("{:02}", value));
            } else {
                out.push_str(&value.to_string());
            }
            started = true;
        }
    }

    if show_millis {
        // if secs was 0, this looks weird with num like .500
        if out.is_empty() {
            out.push('0');
        }
        out.push('.');
        out.push_str(&format!("{:03}", millis));
    }

    out
}

pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Parse an XDG base directory environment variable.
/// Per the XDG Base Directory Specification, only absolute paths are valid;
/// unset, empty, or relative values are ignored.
pub fn xdg_dir_from_env_os(val: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(val?);
    if path.is_absolute() {
        Some(path)
    } else {
        if !path.as_os_str().is_empty() {
            log::debug!("Ignoring relative XDG directory path: {path:?}");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn render_time_test_0ms() {
        assert_eq!(render_time(0_u128, true), "");
    }
    #[test]
    fn render_time_test_0s() {
        assert_eq!(render_time(0_u128, false), "");
    }
    #[test]
    fn render_time_test_500ms() {
        assert_eq!(render_time(500_u128, true), "0.500");
    }
    #[test]
    fn render_time_test_500ms_no_millis() {
        assert_eq!(render_time(500_u128, false), "");
    }
    #[test]
    fn render_time_test_10s() {
        assert_eq!(render_time(10_000_u128, true), "10.000");
    }
    #[test]
    fn render_time_test_90s() {
        assert_eq!(render_time(90_000_u128, true), "01:30.000");
    }
    #[test]
    fn render_time_test_10110s() {
        assert_eq!(render_time(10_110_000_u128, true), "02:48:30.000");
    }
    #[test]
    fn render_time_test_1d() {
        assert_eq!(render_time(86_400_000_u128, false), "1:00:00:00");
    }

    #[test]
    fn test_color_sequence_wrappers() {
        for (ansi, zsh, bash) in [
            (
                "\x1b[31mred\x1b[0m",
                "%{\x1b[31m%}red%{\x1b[0m%}",
                "\\[\x1b[31m\\]red\\[\x1b[0m\\]",
            ),
            // A hyperlink, terminated either way, draws only its text.
            (
                "\x1b]8;;https://x\x1b\\aaa\x1b]8;;\x07|",
                "%{\x1b]8;;https://x\x1b\\%}aaa%{\x1b]8;;\x07%}|",
                "\\[\x1b]8;;https://x\x1b\\\\]aaa\\[\x1b]8;;\x07\\]|",
            ),
            ("\x1b[J", "%{\x1b[J%}", "\\[\x1b[J\\]"),
            // Bash escaped the backslash of a terminator, and all belong to it.
            (
                "\x1b]8;;x\x1b\\\\\\\\a",
                "%{\x1b]8;;x\x1b\\%}\\\\\\a",
                "\\[\x1b]8;;x\x1b\\\\\\\\\\]a",
            ),
            ("a\x07b", "a%{\x07%}b", "a\\[\x07\\]b"),
            ("one\ntwo", "one\ntwo", "one\ntwo"),
            ("herpaderp", "herpaderp", "herpaderp"),
            ("", "", ""),
        ] {
            assert_eq!(zsh, wrap_colorseq_for_shell(ansi.to_owned(), Shell::Zsh));
            assert_eq!(zsh, wrap_colorseq_for_shell(ansi.to_owned(), Shell::Tcsh));
            assert_eq!(bash, wrap_colorseq_for_shell(ansi.to_owned(), Shell::Bash));
            assert_eq!(ansi, wrap_colorseq_for_shell(ansi.to_owned(), Shell::Fish));
        }
    }

    #[test]
    fn bash_draws_a_prompt_as_the_terminal_is_given_it() {
        use crate::config::parse_style_string;
        use crate::painted::Painted;
        use crate::segment::Segment;

        let mut segments =
            Segment::from_text(None, "\x1b]8;;https://x\x1b\\a\\b$c`d\x1b]8;;\x1b\\ ");
        segments.extend(Segment::untrusted(
            parse_style_string("red", None),
            "\x1b]8;;https://x\x1b\\v\\1$x\x1b]8;;\x07\x1b[1m%",
        ));
        segments.extend(Segment::from_text(None, r"\a$b"));
        let painted = Painted::new(&segments, None);
        let prompt = wrap_colorseq_for_shell(painted.escaped_for(Shell::Bash), Shell::Bash);

        // An interactive bash marks where each control begins and ends.
        // Expanding a prompt with `@P` needs bash 4.4.
        let script = r#"[ -n "$BASH_VERSION" ] && printf '%s' "${1@P}""#;
        let arguments = ["--norc", "--noprofile", "-i", "-c", script, "bash", &prompt];
        let Some(output) = exec_timeout(
            create_command("bash")
                .expect("cmd creation failed")
                .args(arguments),
            Duration::from_secs(10),
        ) else {
            eprintln!("bash is not here, or is not a version these tests can ask: skipped");
            return;
        };
        let drawn = painted.to_string();
        assert_eq!(drawn, output.stdout.replace(['\x01', '\x02'], ""));
        let unmarked: String = output
            .stdout
            .split('\x01')
            .map(|part| part.split_once('\x02').map_or(part, |(_, after)| after))
            .collect();
        assert_eq!(anstream::adapter::strip_str(&drawn).to_string(), unmarked);
    }

    #[test]
    fn test_get_command_string_output() {
        let case1 = CommandOutput {
            stdout: String::from("stdout"),
            stderr: String::from("stderr"),
        };
        assert_eq!(get_command_string_output(case1), "stdout");
        let case2 = CommandOutput {
            stdout: String::new(),
            stderr: String::from("stderr"),
        };
        assert_eq!(get_command_string_output(case2), "stderr");
    }

    #[test]
    fn test_write_file_atomic() -> Result<()> {
        // Create a temporary file for testing
        let tmp_dir = tempdir()?;
        let path = tmp_dir.path().join("test_config.toml");

        let expected = "test data";
        write_file_atomic(&path, expected, false).unwrap();

        let actual_data = read_file(&path)?;
        assert_eq!(actual_data, expected);

        tmp_dir.close()
    }

    #[test]
    fn test_write_file_atomic_already_exists() -> Result<()> {
        let tmp_dir = tempdir()?;
        let tmp_file_path = tmp_dir.path().join("test_config.toml");

        write_file(&tmp_file_path, "existing data")?;

        let err = write_file_atomic(&tmp_file_path, "should not contain this", false).unwrap_err();
        assert!(err.contains("--force"));

        let actual_data = read_file(&tmp_file_path)?;
        assert_eq!(actual_data, "existing data");

        tmp_dir.close()
    }

    #[test]
    fn test_write_file_atomic_overwrite() -> Result<()> {
        let tmp_dir = tempdir()?;
        let path = tmp_dir.path().join("test_config.toml");

        write_file(&path, "existing data")?;

        let expected = "test data";
        write_file_atomic(&path, expected, true).unwrap();

        let actual = read_file(&path)?;
        assert_eq!(actual, expected);

        tmp_dir.close()
    }

    #[test]
    fn read_file_rejects_directories() -> Result<()> {
        let tmp_dir = tempfile::tempdir()?;

        let error = read_file(tmp_dir.path()).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("is not a file"));
        tmp_dir.close()
    }

    #[test]
    fn read_file_rejects_files_larger_than_100_mib() -> Result<()> {
        let tmp_dir = tempdir()?;
        let tmp_file = tmp_dir.path().join("large-file");
        let file = std::fs::File::create(&tmp_file)?;
        file.set_len(MAX_FILE_SIZE + 1)?;

        let error = read_file(&tmp_file).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("is too large"));
        tmp_dir.close()
    }

    #[cfg(unix)]
    #[test]
    fn read_file_rejects_non_regular_files() -> Result<()> {
        use nix::sys::stat::Mode;
        use std::sync::mpsc::channel;

        let tmp_dir = tempdir()?;
        let fifo = tmp_dir.path().join("package.json");
        nix::unistd::mkfifo(&fifo, Mode::S_IRUSR)?;

        // A blocked `open` cannot be interrupted from this thread, so read from a
        // worker and fail the test instead of hanging the suite if it does not return.
        let (tx, rx) = channel();
        std::thread::spawn(move || tx.send(read_file(fifo)));

        let error = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("read_file blocked on a FIFO")
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("is not a file"));
        tmp_dir.close()
    }

    /// Symlinked config files, such as a `package.json` or `.haxerc` kept in a
    /// dotfiles repository, must keep working.
    #[cfg(unix)]
    #[test]
    fn read_file_follows_symlinks_to_files() -> Result<()> {
        let tmp_dir = tempdir()?;
        let target = tmp_dir.path().join("target.json");
        write_file(&target, r#"{"version":"1.2.3"}"#)?;
        let package_json = tmp_dir.path().join("package.json");
        std::os::unix::fs::symlink(&target, &package_json)?;

        assert_eq!(read_file(&package_json)?, r#"{"version":"1.2.3"}"#);

        tmp_dir.close()
    }
}
