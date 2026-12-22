//! Records the exit code of each part of a job's pipeline.
//!
//! Bash reports only the last part of `test | tail`, so a failed test run looks
//! like a pass. A small startup file (the recorder) makes the shell that runs
//! the caller's command write its `PIPESTATUS` to a file (the record) when it
//! exits. The Linux runner and both guest agents share this module.
//!
//! The record is a report, never evidence: the job owns the shell that writes
//! it and could write anything. No outcome, retry or billing may depend on it.

use crate::Command;
use std::{
    fs::File,
    io::{self, Read},
};

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::Recording;

/// Entry the runner adds to [`Command::env`] to ask a guest agent for the
/// record. Runners and agents ship separately, and an older runner refuses an
/// `Exit` frame with a field it does not know and would then lose the job's
/// result. An agent therefore sends the field only when this entry asks for it.
/// Agents never pass the entry on to the job.
pub const REQUEST_ENV: &str = "MOTOR_PIPESTATUS";
/// The only value of [`REQUEST_ENV`] that asks for the record.
pub const REQUEST_VALUE: &str = "1";
/// Name of the record in the directory that holds it.
pub const RECORD_FILE: &str = "pipestatus";
/// Name of the recorder in the directory that holds it.
pub const RECORDER_FILE: &str = "pipestatus.sh";
/// Folder of both files in the Windows job VM, which runs one job.
pub const WINDOWS_DIRECTORY: &str = r"C:\ProgramData\MotorPipestatus";
pub const MIN_ENTRIES: usize = 2;
pub const MAX_ENTRIES: usize = 64;
/// Size of the preallocated record. The longest valid line, 64 three-digit
/// codes with separators and a newline, takes half of it.
pub const RECORD_BYTES: usize = 512;

/// Whether `command` may contain a pipeline. Every other command starts without
/// the recorder: an EXIT trap stops bash from replacing itself with a single
/// command, so a crash by signal would be reported differently.
pub fn wanted(command: &str) -> bool {
    command.contains('|')
}

/// Whether the runner asked for the record of this command.
pub fn requested(command: &Command) -> bool {
    wanted(&command.command)
        && command.env.get(REQUEST_ENV).map(String::as_str) == Some(REQUEST_VALUE)
}

/// The recorder for a record at `record`, a path as bash spells it. `None` if
/// the path has a character that would need quoting inside the trap.
///
/// The order inside the trap matters. `PIPESTATUS` is read before any other
/// command replaces it. `set +x` and the redirection of the whole group keep a
/// `set -x` trace unchanged. `1<>` writes into the existing file, also under
/// `set -o noclobber`, and `|| :` keeps `set -e` from changing the exit code.
/// A command that calls `exec` or sets its own EXIT trap records nothing.
pub fn recorder(record: &str) -> Option<String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._:-".contains(c);
    if record.is_empty() || !record.chars().all(plain) {
        return None;
    }
    // Explicit "\n": bash reads a carriage return as part of the command.
    Some(format!(
        "unset BASH_ENV\ntrap '{{ __motor_ps=\"${{PIPESTATUS[*]}}\"; set +x; printf \"%s\\n\" \"$__motor_ps\" 1<>\"{record}\" || :; }} 2>/dev/null' EXIT\n"
    ))
}

/// The bytes a record holds before the job starts. Allocating them up front
/// lets the shell report even after the job has filled the disk.
pub fn blank() -> [u8; RECORD_BYTES] {
    [b' '; RECORD_BYTES]
}

/// The codes in a record: one line of 2 to 64 decimal numbers from 0 to 255,
/// separated by single spaces. Only the blank padding may follow the line.
pub fn parse(record: &[u8]) -> Option<Vec<i32>> {
    if record.len() > RECORD_BYTES {
        return None;
    }
    let end = record.iter().position(|byte| *byte == b'\n')?;
    let (line, rest) = (&record[..end], &record[end + 1..]);
    if !rest.iter().all(|byte| *byte == b' ') {
        return None;
    }
    let codes = std::str::from_utf8(line)
        .ok()?
        .split(' ')
        .map(|code| {
            let digits = matches!(code.len(), 1..=3) && code.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| code.parse().ok()).flatten()
        })
        .collect::<Option<Vec<i32>>>()?;
    checked(codes)
}

/// `codes` if they could be a pipeline's. Used on a record's numbers and on
/// those a guest agent sends.
pub fn checked(codes: Vec<i32>) -> Option<Vec<i32>> {
    ((MIN_ENTRIES..=MAX_ENTRIES).contains(&codes.len())
        && codes.iter().all(|code| (0..=255).contains(code)))
    .then_some(codes)
}

/// Read a record through a handle that was opened without following links.
pub fn read(file: File) -> io::Result<Option<Vec<i32>>> {
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut record = Vec::new();
    file.take(RECORD_BYTES as u64 + 1)
        .read_to_end(&mut record)?;
    Ok(parse(&record))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn records_hold_one_line_of_two_to_sixty_four_exit_codes() {
        let padded = |line: &str| {
            let mut record = blank();
            record[..line.len()].copy_from_slice(line.as_bytes());
            parse(&record)
        };
        assert_eq!(padded("1 0\n"), Some(vec![1, 0]));
        assert_eq!(parse(b"4 5 0\n"), Some(vec![4, 5, 0]));
        let longest = vec!["255"; MAX_ENTRIES].join(" ") + "\n";
        assert_eq!(padded(&longest), Some(vec![255; MAX_ENTRIES]));
        for bad in [
            "",
            "\n",
            "0\n",
            "1 0",
            "1  0\n",
            " 1 0\n",
            "1 0 \n",
            "1\t0\n",
            "1 0\r\n",
            "1 256\n",
            "1 0000\n",
            "1 -1\n",
            "1 +1\n",
            "1 x\n",
            "1 0\n2 3\n",
            "1 0\nx",
        ] {
            assert_eq!(parse(bad.as_bytes()), None, "{bad:?}");
            assert_eq!(padded(bad), None, "padded {bad:?}");
        }
        assert_eq!(parse(&blank()), None);
        assert_eq!(parse(b"1 \xff\n"), None);
        let too_many = vec!["0"; MAX_ENTRIES + 1].join(" ") + "\n";
        assert_eq!(parse(too_many.as_bytes()), None);
        let mut too_long = b"1 0\n".to_vec();
        too_long.resize(RECORD_BYTES + 1, b' ');
        assert_eq!(parse(&too_long), None);
        too_long.pop();
        assert_eq!(parse(&too_long), Some(vec![1, 0]));
    }

    #[test]
    fn an_exit_without_a_report_is_the_message_older_peers_know() {
        let encode = |frame: &crate::Frame| {
            let mut bytes = Vec::new();
            crate::write_frame(&mut bytes, frame).unwrap();
            bytes[4..].to_vec()
        };
        let old = br#"{"kind":"exit","code":7}"#;
        assert_eq!(encode(&crate::Frame::exit(7)), old);
        let mut framed = (old.len() as u32).to_be_bytes().to_vec();
        framed.extend(old);
        assert_eq!(
            crate::read_frame(&mut &framed[..]).unwrap(),
            Some(crate::Frame::exit(7))
        );
        let reported = crate::Frame::Exit {
            code: 0,
            pipestatus: Some(vec![1, 0]),
        };
        assert_eq!(
            encode(&reported),
            br#"{"kind":"exit","code":0,"pipestatus":[1,0]}"#
        );
    }

    #[test]
    fn guest_reported_codes_are_checked_like_a_record() {
        assert_eq!(checked(vec![1, 0]), Some(vec![1, 0]));
        for bad in [vec![], vec![0], vec![0, 256], vec![-1, 0], vec![0; 65]] {
            assert_eq!(checked(bad), None);
        }
    }

    #[test]
    fn only_the_exact_request_for_a_piped_command_asks_for_a_record() {
        let command = |command: &str, value: Option<&str>| Command {
            command: command.into(),
            cwd: "/m".into(),
            workspace: "/m".into(),
            env: value
                .map(|value| (REQUEST_ENV.to_owned(), value.to_owned()))
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            source_commit: String::new(),
        };
        assert!(requested(&command("a | b", Some("1"))));
        assert!(!requested(&command("a | b", None)));
        assert!(!requested(&command("a && b", Some("1"))));
        for value in ["", "0", "true", "1 ", "01"] {
            assert!(!requested(&command("a | b", Some(value))), "{value:?}");
        }
    }

    #[test]
    fn the_recorder_has_unix_line_endings_and_refuses_paths_that_need_quoting() {
        let text = recorder("C:/ProgramData/Motor/record").unwrap();
        assert_eq!(
            text,
            "unset BASH_ENV\ntrap '{ __motor_ps=\"${PIPESTATUS[*]}\"; set +x; printf \"%s\\n\" \"$__motor_ps\" 1<>\"C:/ProgramData/Motor/record\" || :; } 2>/dev/null' EXIT\n"
        );
        assert!(!text.contains('\r'));
        for bad in ["", "a b", "a'b", "a\"b", "a$b", "a`b", "C:\\a", "a\nb"] {
            assert_eq!(recorder(bad), None, "{bad:?}");
        }
    }
}
