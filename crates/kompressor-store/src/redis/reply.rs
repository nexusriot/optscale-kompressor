//! Bounded RESP2 decoding for the Redis connection pool.

use std::io::{BufRead, Read};

use super::{Reply, StoreError, io_error};

/// Read one reply.
pub fn read_reply(reader: &mut impl BufRead) -> Result<Reply, StoreError> {
    read_nested(reader, 0)
}

fn read_nested(reader: &mut impl BufRead, depth: usize) -> Result<Reply, StoreError> {
    // The deepest normal response is SCAN's nested list. Never allocate
    // based solely on an untrusted length or recurse without a bound.
    if depth > 16 {
        return Err(StoreError::Redis("reply nested too deeply".into()));
    }
    let mut line = Vec::new();
    reader
        .take(64 * 1024)
        .read_until(b'\n', &mut line)
        .map_err(io_error)?;
    if line.len() < 3 || !line.ends_with(b"\r\n") {
        return Err(StoreError::Redis("the connection closed mid-reply".into()));
    }
    let body = String::from_utf8_lossy(&line[1..line.len() - 2]).into_owned();
    let number = |text: &str| -> Result<i64, StoreError> {
        text.parse()
            .map_err(|_| StoreError::Redis(format!("malformed length {text:?}")))
    };
    match line[0] {
        b'+' => Ok(Reply::Simple(body)),
        b'-' => Ok(Reply::Error(body)),
        b':' => Ok(Reply::Int(number(&body)?)),
        b'$' => {
            let len = number(&body)?;
            if len == -1 {
                return Ok(Reply::Bulk(None));
            }
            if !(0..=512 * 1024 * 1024).contains(&len) {
                return Err(StoreError::Redis("invalid bulk length".into()));
            }
            let mut data = Vec::new();
            reader
                .take(len as u64)
                .read_to_end(&mut data)
                .map_err(io_error)?;
            let mut end = [0; 2];
            reader.read_exact(&mut end).map_err(io_error)?;
            if end != *b"\r\n" {
                return Err(StoreError::Redis("invalid bulk terminator".into()));
            }
            Ok(Reply::Bulk(Some(data)))
        }
        b'*' => {
            let len = number(&body)?;
            if len == -1 {
                return Ok(Reply::Array(None));
            }
            if !(0..=1_000_000).contains(&len) {
                return Err(StoreError::Redis("invalid array length".into()));
            }
            let mut items = Vec::new();
            for _ in 0..len {
                items.push(read_nested(reader, depth + 1)?);
            }
            Ok(Reply::Array(Some(items)))
        }
        other => Err(StoreError::Redis(format!(
            "unexpected reply type {:?}",
            other as char
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_replies_return_errors_without_large_allocations() {
        for reply in [
            "$9223372036854775807\r\n",
            "*9223372036854775807\r\n",
            "$-2\r\n",
            "*-2\r\n",
            "$3\r\nabcxx",
            "$3\r\nab",
            &"*1\r\n".repeat(32),
            &format!("+{}\r\n", "x".repeat(65536)),
        ] {
            assert!(read_reply(&mut reply.as_bytes()).is_err());
        }
    }
}
