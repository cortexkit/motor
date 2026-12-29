use icu_properties::{
    props::{GeneralCategory, GeneralCategoryGroup},
    CodePointMapData,
};

use super::{check, Control, VerifyError};
use crate::go_modules::name::windows_device;

pub(super) struct Entry<'a> {
    pub(super) index: usize,
    pub(super) name: &'a str,
    path: &'a str,
    folded: String,
    is_dir: bool,
}

impl<'a> Entry<'a> {
    pub(super) fn new(
        index: usize,
        name: &'a str,
        path: &'a str,
        is_dir: bool,
    ) -> Result<Self, VerifyError> {
        // The archive may contain an explicit entry for the module root.
        let root = path.is_empty() && is_dir;
        let relative = path.strip_suffix('/').unwrap_or(path);
        if !root && !relative.split('/').all(path_element) {
            return Err(VerifyError::Structure);
        }
        if !is_dir
            && relative
                .rsplit('/')
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case("go.mod"))
            && relative != "go.mod"
        {
            return Err(VerifyError::Structure);
        }
        Ok(Self {
            index,
            name,
            path: relative,
            folded: relative
                .chars()
                .map(|c| if c == '/' { '\0' } else { simple_fold(c) })
                .collect(),
            is_dir,
        })
    }
}

fn path_element(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    !part.is_empty()
        && !part.bytes().all(|byte| byte == b'.')
        && !part.ends_with(['.', ' '])
        && !windows_device(stem)
        && part.chars().all(|c| {
            if c.is_ascii() {
                c.is_ascii_alphanumeric() || " !#$%&()+,-.=@[]^_{}~".contains(c)
            } else {
                GeneralCategoryGroup::Letter
                    .contains(CodePointMapData::<GeneralCategory>::new().get(c))
            }
        })
}

fn simple_fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    unicode_case_mapping::case_folded(c)
        .and_then(|code| char::from_u32(code.get()))
        .unwrap_or(c)
}

pub(super) fn check_collisions(
    control: &Control<'_>,
    entries: &mut [Entry<'_>],
) -> Result<(), VerifyError> {
    // The NUL separators sort before any filename byte, keeping parent paths
    // adjacent to their children even when a sibling shares the same prefix.
    entries.sort_unstable_by(|a, b| a.folded.cmp(&b.folded));
    for pair in entries.windows(2) {
        check(control)?;
        let [a, b] = pair else { unreachable!() };
        if a.path.is_empty() {
            continue;
        }
        let mut a_parts = a.folded.split('\0').peekable();
        let mut b_parts = b.folded.split('\0').peekable();
        for (original_a, original_b) in a.path.split('/').zip(b.path.split('/')) {
            if a_parts.next() != b_parts.next() {
                break;
            }
            if original_a != original_b
                || (a_parts.peek().is_none() && (!a.is_dir || b_parts.peek().is_none()))
            {
                return Err(VerifyError::Structure);
            }
        }
    }
    Ok(())
}
