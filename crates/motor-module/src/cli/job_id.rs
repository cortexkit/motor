//! The shortened job IDs that `ck motor list` shows, for the commands that need
//! the whole ID to find the job's secret.

use super::{operator, OptionKey, EXIT_REFUSED};
use crate::motor::{find_job, first::job_prefix};
use motor_protocol::Uuid;

/// Where `args` has a shortened job ID. A full one needs no answer from
/// ck-motor, and the value of `--secret-file` is a path whatever it looks like.
fn shortened(args: &[String]) -> Option<usize> {
    let mut words = args.iter().enumerate();
    while let Some((at, word)) = words.next() {
        let option = super::Command::Cancel.option(word).map(|spec| spec.key);
        if option == Some(OptionKey::SecretFile) {
            words.next();
        } else if word.parse::<Uuid>().is_err() && job_prefix(word).is_some() {
            return Some(at);
        }
    }
    None
}

/// `args` with a shortened job ID completed by ck-motor, or the exit status
/// after it said why it can't. Arguments that `valid` refuses come back without
/// a question to ck-motor, so that the caller reports what is wrong with them.
pub(super) async fn complete(
    name: &str,
    args: &[String],
    valid: impl FnOnce(&[String]) -> bool,
) -> Result<Vec<String>, u8> {
    let mut full = args.to_vec();
    let Some(at) = shortened(args) else {
        return Ok(full);
    };
    let request = find_job::Request {
        job_id: std::mem::replace(&mut full[at], Uuid::nil().to_string()),
    };
    if !valid(&full) {
        return Ok(full);
    }
    match operator::call::<find_job::Reply>(
        find_job::OPERATION,
        request,
        "find a job by the start of its ID",
    )
    .await
    {
        Ok(reply) => {
            full[at] = reply.job_id.to_string();
            Ok(full)
        }
        Err(message) => {
            eprintln!("ck motor {name}: {message}");
            Err(EXIT_REFUSED)
        }
    }
}
