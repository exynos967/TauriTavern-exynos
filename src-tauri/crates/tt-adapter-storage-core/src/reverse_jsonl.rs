use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const BLOCK_BYTES: usize = 64 * 1024;

/// Reads a `\n`-terminated JSONL file backwards from a byte offset using a single blocking handle
/// and an in-place cursor so skipped lines allocate zero heap memory.
pub struct ReverseJsonlReader {
    file: File,
    file_len: u64,
    /// File offset of `buf[0]`.
    buf_offset: u64,
    /// Valid unconsumed prefix inside `buf` is `buf[..cursor]`.
    buf: Vec<u8>,
    cursor: usize,
}

impl ReverseJsonlReader {
    /// Opens a JSONL file positioned at its end, returning `Ok(None)` if it does not exist.
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let file_len = file.metadata()?.len();
        Self::from_open_file(file, file_len, file_len).map(Some)
    }

    /// Opens a JSONL file positioned at `end_offset` (clamped to `file_len`).
    pub fn open_at(path: &Path, end_offset: u64) -> io::Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let file_len = file.metadata()?.len();
        let clamped = end_offset.min(file_len);
        Self::from_open_file(file, file_len, clamped).map(Some)
    }

    fn from_open_file(file: File, file_len: u64, end_offset: u64) -> io::Result<Self> {
        let mut reader = Self {
            file,
            file_len,
            buf_offset: end_offset,
            buf: Vec::new(),
            cursor: 0,
        };
        if end_offset > 0 {
            reader.prepend_block()?;
        }
        Ok(reader)
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// True if the file is empty or the byte immediately before the current end offset is `\n`.
    pub fn ends_with_newline(&self) -> bool {
        self.cursor == 0 || self.buf[self.cursor - 1] == b'\n'
    }

    /// Returns `(line_end_offset, line_bytes_without_newline)` for the previous record, borrowing
    /// directly from the internal block buffer without per-line allocation.
    pub fn previous_line(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        let Some((start, end, end_offset)) = self.find_previous_bounds()? else {
            return Ok(None);
        };
        Ok(Some((end_offset, &self.buf[start..end])))
    }

    /// Skips the previous record without copying its bytes and returns its file end offset.
    pub fn skip_previous(&mut self) -> io::Result<Option<u64>> {
        Ok(self
            .find_previous_bounds()?
            .map(|(_, _, end_offset)| end_offset))
    }

    fn find_previous_bounds(&mut self) -> io::Result<Option<(usize, usize, u64)>> {
        if self.cursor == 0 {
            return Ok(None);
        }
        let mut search_end = self.cursor - 1;
        loop {
            if let Some(index) = memchr::memrchr(b'\n', &self.buf[..search_end]) {
                let end_offset = self.buf_offset + self.cursor as u64;
                let line_end = self.cursor - 1;
                let line_start = index + 1;
                self.cursor = line_start;
                return Ok(Some((line_start, line_end, end_offset)));
            }
            if self.buf_offset == 0 {
                let end_offset = self.cursor as u64;
                let line_end = self.cursor - 1;
                self.cursor = 0;
                return Ok(Some((0, line_end, end_offset)));
            }
            search_end = self.prepend_block()?;
        }
    }

    /// Prepends at least `max(BLOCK_BYTES, self.cursor)` bytes before `buf_offset` so total copying
    /// across arbitrarily long lines remains linear.
    fn prepend_block(&mut self) -> io::Result<usize> {
        let read_len = self.buf_offset.min(BLOCK_BYTES.max(self.cursor) as u64) as usize;
        let new_offset = self.buf_offset - read_len as u64;
        let total = read_len + self.cursor;
        let mut next = vec![0u8; total];
        if self.cursor > 0 {
            next[read_len..].copy_from_slice(&self.buf[..self.cursor]);
        }
        self.file.seek(SeekFrom::Start(new_offset))?;
        self.file.read_exact(&mut next[..read_len])?;
        self.buf = next;
        self.buf_offset = new_offset;
        self.cursor = total;
        Ok(read_len)
    }
}

#[cfg(test)]
mod tests {
    use super::ReverseJsonlReader;
    use std::fs;

    #[test]
    fn reverse_jsonl_reader_handles_multi_block_lines_skip_and_anchor_seek() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let path = temp.path().join("history.jsonl");
        let long_payload = "a".repeat(90 * 1024);
        let lines = [
            "{\"seq\":1,\"body\":\"first\"}".to_string(),
            format!("{{\"seq\":2,\"body\":\"{long_payload}\"}}"),
            "{\"seq\":3,\"body\":\"third\"}".to_string(),
            "{\"seq\":4,\"body\":\"fourth\"}".to_string(),
        ];
        let mut raw = String::new();
        let mut end_offsets = Vec::new();
        for line in &lines {
            raw.push_str(line);
            raw.push('\n');
            end_offsets.push(raw.len() as u64);
        }
        fs::write(&path, raw.as_bytes()).expect("write jsonl");

        let mut reader = ReverseJsonlReader::open(&path)
            .expect("open")
            .expect("exists");
        assert!(reader.ends_with_newline());
        assert_eq!(
            reader.skip_previous().expect("skip 4"),
            Some(end_offsets[3])
        );
        let (off3, l3) = reader.previous_line().expect("read 3").expect("line 3");
        assert_eq!(off3, end_offsets[2]);
        assert_eq!(l3, lines[2].as_bytes());
        let (off2, l2) = reader.previous_line().expect("read 2").expect("line 2");
        assert_eq!(off2, end_offsets[1]);
        assert_eq!(l2, lines[1].as_bytes());
        let (off1, l1) = reader.previous_line().expect("read 1").expect("line 1");
        assert_eq!(off1, end_offsets[0]);
        assert_eq!(l1, lines[0].as_bytes());
        assert!(reader.previous_line().expect("eof").is_none());

        let mut anchored = ReverseJsonlReader::open_at(&path, end_offsets[1])
            .expect("open at anchor")
            .expect("exists");
        let (off2_a, l2_a) = anchored.previous_line().expect("read 2").expect("line 2");
        assert_eq!(off2_a, end_offsets[1]);
        assert_eq!(l2_a, lines[1].as_bytes());
    }
}
