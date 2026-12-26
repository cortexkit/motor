//! A job's output on a Windows console. Rust's standard output refuses bytes there
//! that aren't UTF-8. If such a byte stays in its line buffer, every later write
//! fails too, so a single one could end the visible output.

use std::io::{self, IsTerminal, Write};

/// Writes everything through unchanged, except on a Windows console. There a byte
/// that isn't UTF-8 is replaced. A job's output arrives in pieces, and a character
/// that is cut at the end of one is put together with the start of the next.
pub(super) struct Console<W: Write> {
    inner: W,
    console: bool,
    /// The beginning of a character whose other bytes are still to come.
    cut: Vec<u8>,
}

impl<W: Write + IsTerminal> Console<W> {
    pub(super) fn new(inner: W) -> Self {
        let console = cfg!(windows) && inner.is_terminal();
        Self::with(inner, console)
    }
}

impl<W: Write> Console<W> {
    fn with(inner: W, console: bool) -> Self {
        Self {
            inner,
            console,
            cut: Vec::new(),
        }
    }
}

impl<W: Write> Write for Console<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.console {
            return self.inner.write(bytes);
        }
        let mut all = std::mem::take(&mut self.cut);
        all.extend_from_slice(bytes);
        let (mut rest, mut text) = (&all[..], String::new());
        while let Err(error) = std::str::from_utf8(rest) {
            let (good, after) = rest.split_at(error.valid_up_to());
            text.push_str(&String::from_utf8_lossy(good));
            let Some(bad) = error.error_len() else {
                self.cut = after.to_vec();
                rest = &[];
                break;
            };
            text.push(char::REPLACEMENT_CHARACTER);
            rest = &after[bad..];
        }
        text.push_str(&String::from_utf8_lossy(rest));
        self.inner.write_all(text.as_bytes())?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Drop for Console<W> {
    fn drop(&mut self) {
        if !self.cut.is_empty() {
            let _ = write!(self.inner, "{}", char::REPLACEMENT_CHARACTER);
            let _ = self.inner.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes only UTF-8, and nothing any more after a refusal, as Rust's standard
    /// output does on a Windows console.
    #[derive(Default)]
    struct Picky(Vec<u8>, bool);

    impl Write for &mut Picky {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1 |= std::str::from_utf8(bytes).is_err();
            if self.1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_console_shows_what_follows_a_byte_that_is_not_utf8() {
        let mut shown = Picky::default();
        let mut console = Console::with(&mut shown, true);
        // `ü` in an old code page, then a euro sign and an emoji in pieces.
        for record in [
            &b"fr\xfc"[..],
            b"her\n",
            b"5 \xe2",
            b"\x82",
            b"\xac \xf0\x9f",
            b"\x98\x80\n\xe2",
        ] {
            console.write_all(record).unwrap();
            console.flush().unwrap();
        }
        drop(console);
        assert_eq!(
            String::from_utf8(shown.0).unwrap(),
            "fr\u{fffd}her\n5 € 😀\n\u{fffd}"
        );
    }

    #[test]
    fn redirected_output_stays_byte_for_byte() {
        let mut file = Vec::new();
        let mut console = Console::with(&mut file, false);
        for record in [&b"fr\xfcher\n\xe2"[..], b"\x82\xac\xff"] {
            console.write_all(record).unwrap();
        }
        drop(console);
        assert_eq!(file, b"fr\xfcher\n\xe2\x82\xac\xff");
    }
}
