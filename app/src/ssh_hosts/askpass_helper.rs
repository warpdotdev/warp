//! Warp's executable acting as `ssh`'s `SSH_ASKPASS` helper for a password grant (see
//! [`super::askpass`]).
//!
//! `ssh` runs the helper once per question, passing the question as the only argument and reading
//! the answer from its standard output.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use ipc::{Client, ConnectionAddress};
use warpui::r#async::executor::Background;
use warpui::r#async::{FutureExt as _, block_on};
use zeroize::Zeroizing;

use super::askpass::{
    ADDRESS_ENV, ASK_IN_TERMINAL_ENV, PasswordRequest, PasswordService, TOKEN_ENV,
};

/// `ssh` waits for the helper, so don't hang if Warp doesn't answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Answers `ssh`'s question and exits when this process was started as the helper. Must run before
/// any other startup work.
pub fn run_and_exit_if_requested() {
    let Some(request) = HelperRequest::parse(std::env::args_os().skip(1).collect(), |name| {
        std::env::var(name).ok()
    }) else {
        return;
    };
    std::process::exit(request.run());
}

#[derive(Debug, PartialEq, Eq)]
enum QuestionKind {
    /// Needs a typed answer, such as a password or "yes".
    Answer,
    /// A yes/no question answered through the exit status.
    Confirm,
    /// A message to show, such as asking to touch a security key.
    Notice,
}

#[derive(Debug, PartialEq, Eq)]
struct HelperRequest {
    question: String,
    kind: QuestionKind,
    address: String,
    token: String,
    ask_in_terminal: bool,
}

impl HelperRequest {
    /// Recognizes a helper run: the grant's variables are set and `ssh` passed exactly one
    /// argument. The variables stay set in the tab after `ssh` exits, so the argument count keeps
    /// other runs of Warp's executable from that tab working normally.
    fn parse(args: Vec<OsString>, var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let [question] = <[OsString; 1]>::try_from(args).ok()?;
        let kind = match var("SSH_ASKPASS_PROMPT").as_deref() {
            Some("confirm") => QuestionKind::Confirm,
            Some("none") => QuestionKind::Notice,
            _ => QuestionKind::Answer,
        };
        Some(Self {
            question: question.to_string_lossy().into_owned(),
            kind,
            address: var(ADDRESS_ENV)?,
            token: var(TOKEN_ENV)?,
            ask_in_terminal: var(ASK_IN_TERMINAL_ENV).is_some(),
        })
    }

    /// Returns the exit status for `ssh`: zero when the question was answered.
    fn run(self) -> i32 {
        // Taken before anything attaches to a console, which can repoint the standard handles, so
        // an answer can only ever reach `ssh`.
        let Ok(mut answer_output) = duplicate_stdout() else {
            return 1;
        };
        let answered = match self.kind {
            QuestionKind::Notice => {
                if self.ask_in_terminal {
                    let _ = terminal::show(&self.question);
                }
                true
            }
            QuestionKind::Confirm => {
                self.ask_in_terminal
                    && terminal::ask(&format!("{} (yes/no) ", self.question), true)
                        .is_ok_and(|answer| is_yes(&answer))
            }
            QuestionKind::Answer => {
                let answer =
                    request_password(&self.address, &self.token, &self.question).or_else(|| {
                        self.ask_in_terminal
                            .then(|| terminal::ask(&self.question, shows_typing(&self.question)))
                            .and_then(Result::ok)
                    });
                answer.is_some_and(|answer| {
                    writeln!(answer_output, "{}", answer.as_str())
                        .and_then(|()| answer_output.flush())
                        .is_ok()
                })
            }
        };
        if answered { 0 } else { 1 }
    }
}

/// Whether the user should see what they type: only for `ssh`'s yes/no questions, since every
/// other question it asks through the helper may be a secret.
fn shows_typing(question: &str) -> bool {
    let question = question.to_lowercase();
    question.contains("(yes/no") || question.contains("'yes', 'no'")
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_lowercase().as_str(), "yes" | "y")
}

/// Asks Warp for the granted password, returning `None` if this isn't the prompt it was granted
/// for or Warp can't be reached.
pub(super) fn request_password(
    address: &str,
    token: &str,
    prompt: &str,
) -> Option<Zeroizing<String>> {
    let background_executor = Arc::new(Background::new(1, |_| "ssh-askpass".to_owned()));
    let address = ConnectionAddress::from(address.to_owned());
    let request = PasswordRequest {
        token: token.to_owned(),
        prompt: prompt.to_owned(),
    };
    let response = block_on(
        async move {
            let client = Client::connect(address, background_executor).await.ok()?;
            ipc::service_caller::<PasswordService>(Arc::new(client))
                .call(request)
                .await
                .ok()
        }
        .with_timeout(REQUEST_TIMEOUT),
    )
    .ok()
    .flatten()?;
    response.password.map(Zeroizing::new)
}

#[cfg(windows)]
fn duplicate_stdout() -> io::Result<File> {
    use std::os::windows::io::AsHandle as _;
    Ok(File::from(io::stdout().as_handle().try_clone_to_owned()?))
}

#[cfg(unix)]
fn duplicate_stdout() -> io::Result<File> {
    use std::os::fd::AsFd as _;
    Ok(File::from(io::stdout().as_fd().try_clone_to_owned()?))
}

/// The terminal `ssh` runs in, reached through its console.
#[cfg(windows)]
mod terminal {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::io::AsRawHandle as _;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT,
        ENABLE_PROCESSED_INPUT, FreeConsole, GetConsoleMode, ReadConsoleW, SetConsoleMode,
        WriteConsoleW,
    };
    use zeroize::Zeroizing;

    struct Console {
        input: File,
        output: File,
    }

    impl Console {
        fn attach() -> io::Result<Self> {
            // The console this process started with may be a hidden one of its own, and a windowed
            // build has none, so always use `ssh`'s.
            // SAFETY: Neither call takes pointers.
            unsafe {
                let _ = FreeConsole();
                AttachConsole(ATTACH_PARENT_PROCESS)?;
            }
            Ok(Self {
                input: OpenOptions::new().read(true).write(true).open("CONIN$")?,
                output: OpenOptions::new().read(true).write(true).open("CONOUT$")?,
            })
        }

        fn write(&self, text: &str) -> io::Result<()> {
            let text: Vec<u16> = text.encode_utf16().collect();
            // SAFETY: `output` is an open console handle and `text` outlives the call.
            unsafe { WriteConsoleW(handle(&self.output), &text, None, None)? };
            Ok(())
        }

        fn read_line(&self) -> io::Result<Zeroizing<String>> {
            let mut line = Zeroizing::new(Vec::<u16>::with_capacity(256));
            let mut chunk = Zeroizing::new([0u16; 256]);
            loop {
                let mut read = 0u32;
                // SAFETY: `chunk` has room for `chunk.len()` UTF-16 units and outlives the call.
                unsafe {
                    ReadConsoleW(
                        handle(&self.input),
                        chunk.as_mut_ptr().cast(),
                        chunk.len() as u32,
                        &mut read,
                        None,
                    )?
                };
                line.extend_from_slice(&chunk[..read as usize]);
                if read == 0 || line.last() == Some(&u16::from(b'\n')) {
                    break;
                }
            }
            let mut text = Zeroizing::new(
                String::from_utf16(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
            );
            let len = text.trim_end_matches(['\r', '\n']).len();
            text.truncate(len);
            Ok(text)
        }
    }

    fn handle(file: &File) -> HANDLE {
        HANDLE(file.as_raw_handle())
    }

    pub fn ask(question: &str, show_typing: bool) -> io::Result<Zeroizing<String>> {
        let console = Console::attach()?;
        console.write(question)?;
        let input = handle(&console.input);
        let mut original = CONSOLE_MODE::default();
        // SAFETY: `input` is an open console handle and `original` outlives the call.
        unsafe { GetConsoleMode(input, &mut original)? };
        let line_mode = original | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT;
        let mode = if show_typing {
            line_mode | ENABLE_ECHO_INPUT
        } else {
            line_mode & !ENABLE_ECHO_INPUT
        };
        // SAFETY: `input` is an open console handle.
        unsafe { SetConsoleMode(input, mode)? };
        let answer = console.read_line();
        // SAFETY: `input` is an open console handle.
        let _ = unsafe { SetConsoleMode(input, original) };
        if !show_typing {
            console.write("\r\n")?;
        }
        answer
    }

    pub fn show(message: &str) -> io::Result<()> {
        Console::attach()?.write(&format!("{message}\r\n"))
    }
}

/// The terminal `ssh` runs in, reached through its controlling TTY.
#[cfg(unix)]
mod terminal {
    use std::fs::{File, OpenOptions};
    use std::io::{self, BufRead as _, BufReader, Write as _};
    use std::os::fd::AsRawFd as _;

    use zeroize::Zeroizing;

    fn open() -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open("/dev/tty")
    }

    pub fn ask(question: &str, show_typing: bool) -> io::Result<Zeroizing<String>> {
        let mut tty = open()?;
        tty.write_all(question.as_bytes())?;
        tty.flush()?;
        let original = if show_typing {
            None
        } else {
            Some(hide_typing(&tty)?)
        };
        let mut line = Zeroizing::new(String::with_capacity(256));
        let read = BufReader::new(&tty).read_line(&mut line);
        if let Some(original) = original {
            // SAFETY: `original` came from `tcgetattr` on this descriptor.
            unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &original) };
            tty.write_all(b"\n")?;
        }
        read?;
        let len = line.trim_end_matches(['\r', '\n']).len();
        line.truncate(len);
        Ok(line)
    }

    /// Turns off echo, returning the settings to restore.
    fn hide_typing(tty: &File) -> io::Result<libc::termios> {
        let fd = tty.as_raw_fd();
        // SAFETY: `termios` is plain data, filled in by `tcgetattr` before it's read.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open and `original` outlives the call.
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut hidden = original;
        hidden.c_lflag &= !libc::ECHO;
        // SAFETY: `fd` is open and `hidden` outlives the call.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(original)
    }

    pub fn show(message: &str) -> io::Result<()> {
        writeln!(open()?, "{message}")
    }
}

#[cfg(test)]
#[path = "askpass_helper_tests.rs"]
mod tests;
