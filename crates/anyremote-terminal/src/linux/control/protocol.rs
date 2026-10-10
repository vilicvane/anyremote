use super::{Event, PaneId, invalid};
use std::io;

const MAX_LINE: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;

pub(super) enum Record {
    Response { lines: Vec<Vec<u8>>, failed: bool },
    Event(Event),
}

#[derive(Default)]
pub(super) struct Decoder {
    bytes: Vec<u8>,
    start: usize,
    block: Option<(Vec<u8>, Vec<Vec<u8>>, usize)>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.start != 0 {
            self.bytes.drain(..self.start);
            self.start = 0;
        }
        if self.bytes.len() + bytes.len() > MAX_LINE {
            return Err(invalid("tmux control line exceeds limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    pub fn next(&mut self) -> io::Result<Option<Record>> {
        while let Some(length) = self.bytes[self.start..].iter().position(|b| *b == b'\n') {
            let line = &self.bytes[self.start..self.start + length];
            self.start += length + 1;
            if let Some((id, lines, size)) = &mut self.block {
                let end = line
                    .strip_prefix(b"%end ")
                    .map(|rest| (rest, false))
                    .or_else(|| line.strip_prefix(b"%error ").map(|rest| (rest, true)));
                if let Some((_, failed)) = end.filter(|(rest, _)| *rest == id) {
                    let (_, lines, _) = self.block.take().unwrap();
                    return Ok(Some(Record::Response { lines, failed }));
                }
                *size += line.len() + 1;
                if *size > MAX_RESPONSE || lines.len() >= 65536 {
                    return Err(invalid("tmux command response exceeds limit"));
                }
                lines.push(line.to_vec());
            } else if let Some(id) = line.strip_prefix(b"%begin ") {
                self.block = Some((id.to_vec(), Vec::new(), 0));
            } else if let Some(output) = line.strip_prefix(b"%output ") {
                let split = output
                    .iter()
                    .position(|b| *b == b' ')
                    .ok_or_else(|| invalid("invalid output event"))?;
                if split < 2 || output.first() != Some(&b'%') {
                    return Err(invalid("invalid output pane prefix"));
                }
                let id = std::str::from_utf8(&output[1..split])
                    .map_err(|_| invalid("invalid output pane"))?
                    .parse()
                    .map_err(|_| invalid("invalid output pane"))?;
                return Ok(Some(Record::Event(Event::Output {
                    pane: PaneId(id),
                    bytes: unescape(&output[split + 1..])?,
                })));
            } else if let Some(reason) = line.strip_prefix(b"%exit") {
                return Ok(Some(Record::Event(Event::Exit(reason.to_vec()))));
            } else if line.starts_with(b"%") {
                return Ok(Some(Record::Event(Event::Notification(line.to_vec()))));
            } else if !line.is_empty() {
                return Err(invalid("unexpected unframed tmux output"));
            }
        }
        Ok(None)
    }
}

pub(super) fn unescape(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(input.len());
    let mut offset = 0;
    while offset < input.len() {
        if input[offset] == b'\\' {
            let digits = input
                .get(offset + 1..offset + 4)
                .ok_or_else(|| invalid("truncated tmux octal escape"))?;
            if !(b'0'..=b'3').contains(&digits[0])
                || !digits[1..].iter().all(|v| (b'0'..=b'7').contains(v))
            {
                return Err(invalid("invalid tmux octal escape"));
            }
            output.push((digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + digits[2] - b'0');
            offset += 4;
        } else {
            output.push(input[offset]);
            offset += 1;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_output_and_notification_shaped_response_data() {
        let wire = b"%output %3 a\\000\\134\\033[31m\xff\n%begin 123 8 1\n%output %9 response data\n%end 123 7 1\n%end 123 8 1\n";
        let mut decoder = Decoder::default();
        let mut records = Vec::new();
        for byte in wire {
            decoder.push(&[*byte]).unwrap();
            while let Some(record) = decoder.next().unwrap() {
                records.push(record);
            }
        }
        assert_eq!(records.len(), 2);
        let Record::Event(Event::Output { pane, bytes }) = &records[0] else {
            panic!()
        };
        assert_eq!(*pane, PaneId(3));
        assert_eq!(bytes, b"a\0\\\x1b[31m\xff");
        let Record::Response { lines, failed } = &records[1] else {
            panic!()
        };
        assert!(!failed);
        assert_eq!(
            lines,
            &[
                b"%output %9 response data".to_vec(),
                b"%end 123 7 1".to_vec()
            ]
        );
    }

    #[test]
    fn rejects_bad_escapes_and_oversized_lines() {
        for bad in [b"\\".as_slice(), b"\\12", b"\\999", b"\\400"] {
            assert!(unescape(bad).is_err());
        }
        assert!(Decoder::default().push(&vec![b'x'; MAX_LINE + 1]).is_err());
    }
}
