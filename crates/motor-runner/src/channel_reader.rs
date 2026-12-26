//! Reads the bytes that a VM's I/O thread sends over a channel.

use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::mpsc,
};

struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
}

/// A reader that ends when every sender is gone and all sent bytes were read.
pub(crate) fn reader(receiver: mpsc::Receiver<Vec<u8>>) -> Box<dyn Read + Send> {
    Box::new(ChannelReader {
        receiver,
        pending: VecDeque::new(),
    })
}

impl Read for ChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            match self.receiver.recv() {
                Ok(bytes) => self.pending.extend(bytes),
                Err(_) => return Ok(0),
            }
        }
        let n = buffer.len().min(self.pending.len());
        for byte in &mut buffer[..n] {
            *byte = self.pending.pop_front().unwrap();
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_channel_still_gives_the_rest_of_what_was_sent() {
        let (sender, receiver) = mpsc::channel();
        sender.send(b"first ".to_vec()).unwrap();
        sender.send(b"last".to_vec()).unwrap();
        let mut reader = reader(receiver);
        let mut part = [0; 4];
        assert_eq!(reader.read(&mut part).unwrap(), 4);
        assert_eq!(&part, b"firs");
        drop(sender);
        // An empty buffer takes nothing and doesn't wait for a sender.
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"t last");
        assert_eq!(reader.read(&mut part).unwrap(), 0);
    }
}
