//! Bounded, incremental attach output framing. Input remains raw PTY bytes.

// Keep the codec's visibility explicitly crate-local even if this module is
// later exposed for protocol documentation; it is not a supported public API.
#![allow(clippy::redundant_pub_crate)]

use crate::protocol::AttachEndReason;

pub(crate) const MAX_PAYLOAD: usize = 64 * 1024;
pub(crate) const DATA: u8 = 1;
pub(crate) const END: u8 = 2;

pub(crate) fn header(tag: u8, len: usize) -> [u8; 5] {
    debug_assert!(len <= MAX_PAYLOAD);
    let length = u32::try_from(len)
        .expect("bounded frame length")
        .to_be_bytes();
    [tag, length[0], length[1], length[2], length[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(tag: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = header(tag, payload.len()).to_vec();
        bytes.extend_from_slice(payload);
        bytes
    }

    fn consume(
        decoder: &mut Decoder,
        mut input: &[u8],
        output: &mut Vec<u8>,
        ends: &mut Vec<Option<i32>>,
    ) {
        while !input.is_empty() {
            match decoder.next(&mut input).expect("valid frame") {
                Some(Frame::Data(data)) => output.extend(data),
                Some(Frame::End(AttachEndReason::AgentExited { exit_code })) => {
                    ends.push(exit_code);
                }
                Some(Frame::End(_)) => panic!("unexpected end"),
                None => break,
            }
        }
    }

    #[test]
    fn every_split_and_coalescence_preserve_literal_json_and_exit() {
        let literal = br#"{"type":"attach_ended","reason":{"agent_exited":{"exit_code":99}}}"#;
        let mut bytes = wire(DATA, literal);
        bytes.extend(wire(DATA, b"x"));
        bytes.extend(wire(END, br#"{"agent_exited":{"exit_code":3}}"#));
        for split in 0..=bytes.len() {
            let mut decoder = Decoder::default();
            let mut output = Vec::new();
            let mut ends = Vec::new();
            consume(&mut decoder, &bytes[..split], &mut output, &mut ends);
            consume(&mut decoder, &bytes[split..], &mut output, &mut ends);
            assert_eq!(output, [literal.as_slice(), b"x"].concat());
            assert_eq!(ends, [Some(3)]);
            assert!(decoder.eof().is_ok());
        }
        let mut decoder = Decoder::default();
        let mut output = Vec::new();
        let mut ends = Vec::new();
        for byte in &bytes {
            consume(
                &mut decoder,
                std::slice::from_ref(byte),
                &mut output,
                &mut ends,
            );
        }
        assert_eq!(ends, [Some(3)]);
        assert_eq!(output, [literal.as_slice(), b"x"].concat());
    }

    #[test]
    fn eof_at_every_partial_boundary_is_truncated() {
        let bytes = wire(DATA, b"payload");
        for length in 1..bytes.len() {
            let mut decoder = Decoder::default();
            let mut input = &bytes[..length];
            assert!(decoder.next(&mut input).expect("partial frame").is_none());
            assert!(decoder.eof().is_err());
        }
        assert!(Decoder::default().eof().is_ok());
    }

    #[test]
    fn cancelled_socket_read_preserves_partial_decoder_at_every_boundary() {
        use crate::runtime::io::{AsyncReadExt, AsyncWriteExt};
        use std::future::Future;
        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .build()
            .expect("decoder socket runtime");
        let handle = runtime.handle();
        runtime.block_on(handle.spawn(async {
            let path = std::env::temp_dir().join(format!("vessel-decoder-cancel-{}.sock", std::process::id()));
            let listener = crate::runtime::net::bind_unix_listener(&path).await.expect("decoder listener");
            let mut client = crate::runtime::net::UnixStream::connect(&path).await.expect("decoder client");
            let (mut server, _) = listener.accept().await.expect("decoder server");
            let bytes = wire(DATA, b"partial data must survive cancelled read");
            for split in 1..bytes.len() {
                let mut decoder = Decoder::default();
                let mut buf = [0u8; 128];
                server.write_all(&bytes[..split]).await.expect("partial frame write");
                client.read_exact(&mut buf[..split]).await.expect("partial frame read");
                assert!(decoder.next(&mut &buf[..split]).expect("partial decode").is_none());
                // Poll the real socket read while its peer has sent no more
                // bytes, then cancel it as an unrelated select winner would.
                {
                    let mut pending = std::pin::pin!(client.read(&mut buf));
                    std::future::poll_fn(|cx| {
                        assert!(pending.as_mut().poll(cx).is_pending(), "socket read actually pending");
                        std::task::Poll::Ready(())
                    }).await;
                }
                server.write_all(&bytes[split..]).await.expect("remaining frame write");
                let remaining = bytes.len() - split;
                client.read_exact(&mut buf[..remaining]).await.expect("remaining frame read");
                assert!(matches!(decoder.next(&mut &buf[..remaining]), Ok(Some(Frame::Data(data))) if data == b"partial data must survive cancelled read"));
                assert!(decoder.eof().is_ok());
            }
            drop(listener);
            assert!(!path.exists(), "owned listener cleanup");
        }));
    }

    #[test]
    fn rejected_headers_allocate_no_payload_and_maximum_is_accepted() {
        for bytes in [
            [9, 0, 0, 0, 1],
            [DATA, 0, 1, 0, 1],
            [DATA, 255, 255, 255, 255],
        ] {
            let mut decoder = Decoder::default();
            let mut input = bytes.as_slice();
            assert!(decoder.next(&mut input).is_err());
            assert_eq!(decoder.payload.capacity(), 0);
        }
        let bytes = wire(DATA, &vec![b'x'; MAX_PAYLOAD]);
        let mut decoder = Decoder::default();
        let mut input = bytes.as_slice();
        assert!(
            matches!(decoder.next(&mut input), Ok(Some(Frame::Data(data))) if data.len() == MAX_PAYLOAD)
        );
        for payload in [b"".as_slice(), b"not json", b"{}"] {
            let bytes = wire(END, payload);
            assert!(Decoder::default().next(&mut bytes.as_slice()).is_err());
        }
    }
}

pub(crate) enum Frame {
    Data(Vec<u8>),
    End(AttachEndReason),
}

/// One in-flight payload, never a queue of frames. All progress is synchronous,
/// so cancellation of the caller's next socket read cannot discard frame bytes.
#[derive(Default)]
pub(crate) struct Decoder {
    header: [u8; 5],
    header_used: usize,
    payload: Vec<u8>,
    length: usize,
}

impl Decoder {
    pub(crate) fn next(&mut self, input: &mut &[u8]) -> Result<Option<Frame>, String> {
        if self.header_used < 5 {
            let count = (5 - self.header_used).min(input.len());
            self.header[self.header_used..self.header_used + count]
                .copy_from_slice(&input[..count]);
            self.header_used += count;
            *input = &input[count..];
            if self.header_used < 5 {
                return Ok(None);
            }
            if !matches!(self.header[0], DATA | END) {
                return Err("unknown attach frame tag".into());
            }
            self.length =
                u32::from_be_bytes(self.header[1..5].try_into().expect("fixed header")) as usize;
            // Check BEFORE reserving any advertised payload storage.
            if self.length > MAX_PAYLOAD {
                return Err("attach frame exceeds 64 KiB limit".into());
            }
            self.payload.reserve(self.length);
        }
        let count = (self.length - self.payload.len()).min(input.len());
        self.payload.extend_from_slice(&input[..count]);
        *input = &input[count..];
        if self.payload.len() != self.length {
            return Ok(None);
        }
        let frame = if self.header[0] == DATA {
            Frame::Data(std::mem::take(&mut self.payload))
        } else {
            let reason = serde_json::from_slice(&self.payload)
                .map_err(|error| format!("invalid attach terminal frame: {error}"))?;
            self.payload.clear();
            Frame::End(reason)
        };
        self.header_used = 0;
        self.length = 0;
        Ok(Some(frame))
    }

    pub(crate) fn eof(&self) -> Result<(), String> {
        if self.header_used != 0 {
            Err("truncated attach frame".into())
        } else {
            Ok(())
        }
    }
}
