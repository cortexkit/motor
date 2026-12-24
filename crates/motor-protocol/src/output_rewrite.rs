//! Replaces the path a job saw by the path its caller knows, in output bytes.
//!
//! A runner uses [`Stream`], which holds back a path cut by the end of a write
//! and counts source bytes for durable replay. ck-motor uses [`rewrite_whole`]
//! on one finished record at a time.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Rewrite {
    pub fixed: String,
    pub caller: String,
}

pub struct Page {
    pub bytes: Vec<u8>,
    pub source_len: u64,
}

#[derive(Default)]
pub struct Stream {
    pending: Vec<u8>,
    /// Durable log position read, including bytes waiting for a boundary.
    pub cursor: u64,
}

impl Stream {
    pub fn reset(&mut self, committed: u64) {
        self.pending.clear();
        self.cursor = committed;
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn push(
        &mut self,
        rewrites: &[Rewrite],
        bytes: &[u8],
        eof: bool,
        page_size: usize,
    ) -> Vec<Page> {
        let rules = longest_first(rewrites);
        let mut source = std::mem::take(&mut self.pending);
        source.extend_from_slice(bytes);
        let mut pages = Vec::new();
        let mut page = Page {
            bytes: Vec::new(),
            source_len: 0,
        };
        let mut at = 0;
        while at < source.len() {
            let rest = &source[at..];
            let (emitted, consumed) = match rule_at(&rules, rest, eof, |_, next| boundary(next)) {
                Found::Rule(rule) => (rule.caller.as_bytes(), rule.fixed.len()),
                Found::Nothing => (&source[at..at + 1], 1),
                Found::NeedsMore => break,
            };
            // A replacement is indivisible: its source offset is committed only
            // when all its output bytes are in the same persisted page.
            if !page.bytes.is_empty() && page.bytes.len() + emitted.len() > page_size {
                pages.push(page);
                page = Page {
                    bytes: Vec::new(),
                    source_len: 0,
                };
            }
            page.bytes.extend_from_slice(emitted);
            page.source_len += consumed as u64;
            at += consumed;
        }
        if page.source_len != 0 {
            pages.push(page);
        }
        self.pending.extend_from_slice(&source[at..]);
        debug_assert!(self.pending.len() <= rules.first().map_or(0, |r| r.fixed.len()));
        pages
    }
}

/// Replace every rule's path in `bytes`, or return `None` if none occurs.
///
/// `ends` says whether a path may end before the given byte. With `complete`
/// false the bytes stop at an arbitrary place, so a path that reaches their end
/// may continue elsewhere and stays as it is.
pub fn rewrite_whole(
    rewrites: &[Rewrite],
    bytes: &[u8],
    complete: bool,
    ends: impl Fn(&Rewrite, u8) -> bool,
) -> Option<Vec<u8>> {
    let rules = longest_first(rewrites);
    let mut rewritten: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        match rule_at(&rules, &bytes[at..], complete, &ends) {
            Found::Rule(rule) => {
                let output = rewritten.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
                output.extend_from_slice(&bytes[copied..at]);
                output.extend_from_slice(rule.caller.as_bytes());
                at += rule.fixed.len();
                copied = at;
            }
            Found::Nothing => at += 1,
            Found::NeedsMore => break,
        }
    }
    let mut rewritten = rewritten?;
    rewritten.extend_from_slice(&bytes[copied..]);
    Some(rewritten)
}

fn longest_first(rewrites: &[Rewrite]) -> Vec<&Rewrite> {
    let mut rules: Vec<_> = rewrites.iter().filter(|r| !r.fixed.is_empty()).collect();
    rules.sort_by_key(|r| std::cmp::Reverse(r.fixed.len()));
    rules
}

enum Found<'a> {
    Rule(&'a Rewrite),
    Nothing,
    /// `rest` ends inside a path that later bytes may complete.
    NeedsMore,
}

/// The rule for a path that starts at the first byte of `rest`.
fn rule_at<'a>(
    rules: &[&'a Rewrite],
    rest: &[u8],
    complete: bool,
    ends: impl Fn(&Rewrite, u8) -> bool,
) -> Found<'a> {
    for rule in rules {
        let fixed = rule.fixed.as_bytes();
        if !complete && fixed.starts_with(rest) {
            return Found::NeedsMore;
        }
        if rest.starts_with(fixed) && (rest.len() == fixed.len() || ends(rule, rest[fixed.len()])) {
            return Found::Rule(rule);
        }
    }
    Found::Nothing
}

/// Whether a path may end before `byte`, rather than being the start of a
/// longer name such as `/w/repository` for `/w/repo`.
pub fn boundary(byte: u8) -> bool {
    matches!(
        byte,
        b'/' | b':'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b')'
            | b']'
            | b'}'
            | b'>'
            | b','
            | b';'
            | 0x1b
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(fixed: &str, caller: &str) -> Rewrite {
        Rewrite {
            fixed: fixed.into(),
            caller: caller.into(),
        }
    }

    fn collect(pages: Vec<Page>) -> Vec<u8> {
        pages.into_iter().flat_map(|page| page.bytes).collect()
    }

    #[test]
    fn longest_match_across_every_write_split_and_page_boundary() {
        let rules = [
            rule("/w/repo", "/caller"),
            rule("/w/repo/sub", "/longer/caller/sub"),
        ];
        let source = b"/w/repo/sub:12 /w/repo/)";
        let expected = b"/longer/caller/sub:12 /caller/)";
        for split in 0..=source.len() {
            let mut stream = Stream::default();
            let mut output = collect(stream.push(&rules, &source[..split], false, 1024));
            assert!(stream.pending_len() <= rules[1].fixed.len() + 1);
            output.extend(collect(stream.push(&rules, &source[split..], true, 1024)));
            assert_eq!(output, expected, "split {split}");
        }
        let page_size = 1024 * 1024;
        let mut source = vec![b'x'; page_size - 3];
        source.extend_from_slice(b"/w/repo/sub:12");
        let pages = Stream::default().push(&rules, &source, true, page_size);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].bytes.len(), page_size - 3);
        assert_eq!(pages[0].source_len, (page_size - 3) as u64);
        assert_eq!(pages[1].bytes, b"/longer/caller/sub:12");
        assert_eq!(pages[1].source_len, b"/w/repo/sub:12".len() as u64);
    }

    #[test]
    fn only_listed_boundary_bytes_or_eof_allow_rewriting() {
        let rules = [rule("/w/repo", "/caller")];
        for suffix in ["sitory", "+old", "@debug", "~", "-", ".", "é"] {
            let source = format!("/w/repo{suffix}");
            let output = collect(Stream::default().push(&rules, source.as_bytes(), true, 1024));
            assert_eq!(output, source.as_bytes(), "suffix {suffix}");
        }
        for suffix in [
            "/", ":12", " ", "\t", "\r", "\n", "\"", "'", "`", ")", "]", "}", ">", ",", ";",
            "\x1b", "",
        ] {
            let source = format!("/w/repo{suffix}");
            let output = collect(Stream::default().push(&rules, source.as_bytes(), true, 1024));
            assert_eq!(
                output,
                format!("/caller{suffix}").as_bytes(),
                "suffix {suffix:?}"
            );
        }
    }

    #[test]
    fn eof_resolves_complete_and_partial_paths_without_rescanning_insertions() {
        let rules = [rule("/w/repo", "/w/repo/sub"), rule("/w/repo/sub", "/s")];
        for source in [b"/w/repo".as_slice(), b"/w/repo/sub", b"/w/rep"] {
            for split in 0..=source.len() {
                let mut stream = Stream::default();
                let mut output = collect(stream.push(&rules, &source[..split], false, 1024));
                output.extend(collect(stream.push(&rules, &source[split..], false, 1024)));
                output.extend(collect(stream.push(&rules, &[], true, 1024)));
                let expected = match source {
                    b"/w/repo" => b"/w/repo/sub".as_slice(),
                    b"/w/repo/sub" => b"/s",
                    _ => source,
                };
                assert_eq!(output, expected, "split {split}");
                assert_eq!(stream.pending_len(), 0);
            }
        }
        let binary = b"\0\xffuntouched\x1b\xfe/w/rep\0";
        assert_eq!(
            collect(Stream::default().push(&rules, binary, true, 1024)),
            binary
        );
    }

    #[test]
    fn a_whole_record_is_rewritten_like_a_finished_stream() {
        let rules = [
            rule("/w/repo", "/caller"),
            rule("/w/repo/sub", "/longer/caller/sub"),
        ];
        let whole = |source: &[u8], complete| {
            rewrite_whole(&rules, source, complete, |_, next| boundary(next))
        };
        for source in [
            b"/w/repo/sub:12 /w/repo/) /w/repository \xff/w/repo".as_slice(),
            b"/w/repo/s",
            b"/w/rep",
        ] {
            let streamed = collect(Stream::default().push(&rules, source, true, 1024));
            assert_eq!(whole(source, true).unwrap_or(source.to_vec()), streamed);
        }
        // Nothing to replace needs no copy of the record.
        assert_eq!(whole(b"plain /w/repository", true), None);
        assert_eq!(whole(b"", true), None);
        // The next record may turn this into /w/repo/sub or /w/repository.
        assert_eq!(
            whole(b"/w/repo/x /w/repo", false).unwrap(),
            b"/caller/x /w/repo"
        );
        assert_eq!(whole(b"/w/repo", false), None);
    }
}
