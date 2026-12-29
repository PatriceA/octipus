//! Reads the symbols of one file after the other in a process of its own. The
//! parser cannot be stopped at every step: on 100 KB of nothing but operators
//! it took a gigabyte of memory more each second. Here such a file costs at most
//! [`FILE_TIME`] and [`MEMORY`], and the server keeps running.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use rustix::process::{Resource, Rlimit, setrlimit};
use serde_json::{Value, json};

use super::symbols::{CodeSymbol, Lang, extract_symbols};

/// `octipus code-symbols`: what [`serve`] runs under.
pub const SYMBOLS_ARG: &str = "code-symbols";
/// The time one file gets.
const FILE_TIME: Duration = Duration::from_secs(3);
/// The memory the helper gets; ordinary files of the largest size need 100 MB.
const MEMORY: u64 = 512 << 20;
/// Starts an answer (RFC 7464): whatever else is printed is passed over.
const START: char = '\u{1e}';

static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

/// Read code with `program`, which is `octipus`, from now on. Without it the
/// files are read in this process.
pub fn read_with(program: PathBuf) {
    let _ = PROGRAM.set(program);
}

struct Helper {
    process: Child,
    ask: ChildStdin,
    answers: Receiver<Value>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The reader of one repository; its process starts with the first file.
pub(crate) struct Reader {
    command: Option<(PathBuf, Vec<OsString>)>,
    helper: Option<Helper>,
}

impl Reader {
    pub(crate) fn new() -> Self {
        let command = PROGRAM.get().map(|p| (p.clone(), vec![SYMBOLS_ARG.into()]));
        Self {
            command,
            helper: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn of(program: PathBuf, args: &[&str]) -> Self {
        Self {
            command: Some((program, args.iter().map(Into::into).collect())),
            helper: None,
        }
    }

    /// The symbols of a file; `None` when it cannot be parsed in time. An error
    /// is not about the file: the helper did not start.
    pub(crate) fn symbols(
        &mut self,
        source: &str,
        lang: Lang,
    ) -> std::io::Result<Option<Vec<Value>>> {
        let Some((program, args)) = &self.command else {
            return Ok(in_process(source, lang));
        };
        let helper = match self.helper.take() {
            Some(running) => running,
            None => start(program, args)?,
        };
        let helper = self.helper.insert(helper);
        // It reads a question to its end before it works on it.
        let question = json!({ "lang": lang.name(), "source": source });
        let answer = match writeln!(helper.ask, "{question}") {
            Ok(()) => helper.answers.recv_timeout(FILE_TIME),
            Err(_) => Err(RecvTimeoutError::Disconnected),
        };
        match answer {
            Ok(Value::Array(symbols)) => Ok(Some(symbols)),
            Ok(_) => Ok(None),
            Err(why) => {
                tracing::info!(%why, "A source file was skipped: reading it took too long or failed");
                self.helper = None;
                Ok(None)
            }
        }
    }
}

fn in_process(source: &str, lang: Lang) -> Option<Vec<Value>> {
    let symbols = extract_symbols(source, lang)?;
    Some(symbols.iter().map(CodeSymbol::to_json).collect())
}

fn start(program: &PathBuf, args: &[OsString]) -> std::io::Result<Helper> {
    let mut process = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let (Some(ask), Some(out)) = (process.stdin.take(), process.stdout.take()) else {
        unreachable!("both are piped");
    };
    let (tell, answers) = channel();
    // It ends with the process.
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some((_, answer)) = line.rsplit_once(START)
                && tell
                    .send(serde_json::from_str(answer).unwrap_or_default())
                    .is_err()
            {
                return;
            }
        }
    });
    Ok(Helper {
        process,
        ask,
        answers,
    })
}

/// The helper: a question per line on stdin, an answer per line on stdout,
/// until stdin ends.
pub fn serve() {
    let limit = Rlimit {
        current: Some(MEMORY),
        maximum: Some(MEMORY),
    };
    // Not every system has it; the time limit holds everywhere.
    let _ = setrlimit(Resource::Data, limit);
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let question: Value = serde_json::from_str(&line).unwrap_or_default();
        let lang = question["lang"].as_str().and_then(Lang::named);
        let source = question["source"].as_str().unwrap_or_default();
        let symbols = lang.and_then(|lang| in_process(source, lang));
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{START}{}", Value::from(symbols))
            .and_then(|()| out.flush())
            .is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_helper_has_little_memory_and_no_environment() {
        let args = ["hostile::reads_code", "--exact", "--ignored", "--nocapture"];
        let mut reader = Reader::of(std::env::current_exe().unwrap(), &args);
        assert!(reader.symbols("fn a() {}", Lang::Rust).unwrap().is_some());
        let id = reader.helper.as_ref().unwrap().process.id();
        let about = |what: &str| std::fs::read_to_string(format!("/proc/{id}/{what}")).unwrap();
        let limits = about("limits");
        let data = limits.lines().find(|l| l.starts_with("Max data size"));
        assert!(data.unwrap().contains(&MEMORY.to_string()), "{limits}");
        assert!(!about("environ").contains("PATH="));
        drop(reader);
        assert!(!std::path::Path::new(&format!("/proc/{id}")).exists());
    }
}
