#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use bytes::BytesMut;
use proptest::prelude::*;

use super::*;

const ALL: [TransportKind; 4] = [
    TransportKind::Full,
    TransportKind::Abridged,
    TransportKind::Intermediate,
    TransportKind::PaddedIntermediate,
];

fn seq(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i & 0xff) as u8).collect()
}

fn no_random() -> impl FnMut(&mut [u8]) {
    |buf: &mut [u8]| buf.fill(0)
}

fn encode(enc: &mut FrameEncoder, payload: &[u8]) -> BytesMut {
    let mut out = BytesMut::new();
    enc.encode(payload, &mut out, &mut no_random()).unwrap();
    out
}

/// Encoded frames without the init tag, as the server would send them.
fn server_frame(kind: TransportKind, payload: &[u8]) -> BytesMut {
    encode(&mut FrameEncoder::new(kind, true), payload)
}

// Known-good framing vectors (see `m2_test_vectors.txt`).

#[test]
fn full_pack_vectors() {
    let mut enc = FrameEncoder::new(TransportKind::Full, false);
    assert_eq!(
        hex::encode(encode(&mut enc, &[])),
        "0c0000000000000026ca8d32"
    );

    let mut enc = FrameEncoder::new(TransportKind::Full, false);
    let input = seq(128);
    let out = encode(&mut enc, &input);
    assert_eq!(&out[..4], b"\x8c\0\0\0");
    assert_eq!(&out[4..8], b"\0\0\0\0");
    assert_eq!(&out[8..136], &input[..]);
    assert_eq!(&out[136..], b"\x86s\x957");

    let out = encode(&mut enc, &input);
    assert_eq!(&out[4..8], b"\x01\0\0\0");
    assert_eq!(&out[136..], b"\x96\t\xf0J");
}

#[test]
fn abridged_pack_vectors() {
    let mut enc = FrameEncoder::new(TransportKind::Abridged, false);
    assert_eq!(&encode(&mut enc, &[])[..], b"\xef\0");

    let input = seq(128);
    let mut enc = FrameEncoder::new(TransportKind::Abridged, false);
    let out = encode(&mut enc, &input);
    assert_eq!(&out[..2], b"\xef\x20");
    assert_eq!(&out[2..], &input[..]);

    let input = seq(1024);
    let mut enc = FrameEncoder::new(TransportKind::Abridged, false);
    let out = encode(&mut enc, &input);
    assert_eq!(&out[..5], b"\xef\x7f\0\x01\0");
    assert_eq!(&out[5..], &input[..]);

    // The tag is only sent once.
    let out = encode(&mut enc, &[1, 2, 3, 4]);
    assert_eq!(&out[..], &[1, 1, 2, 3, 4]);
}

#[test]
fn intermediate_pack_vectors() {
    let mut enc = FrameEncoder::new(TransportKind::Intermediate, false);
    assert_eq!(&encode(&mut enc, &[])[..], b"\xee\xee\xee\xee\0\0\0\0");

    let input = seq(128);
    let mut enc = FrameEncoder::new(TransportKind::Intermediate, false);
    let out = encode(&mut enc, &input);
    assert_eq!(&out[..8], b"\xee\xee\xee\xee\x80\0\0\0");
    assert_eq!(&out[8..], &input[..]);
}

#[test]
fn obfuscated_encoders_skip_the_tag() {
    for kind in ALL {
        let out = encode(&mut FrameEncoder::new(kind, true), &[9; 8]);
        let tag = kind.init_tag();
        assert!(tag.is_empty() || !out.starts_with(tag), "{kind:?}");
    }
}

#[test]
fn padded_pack_uses_random_padding() {
    let mut enc = FrameEncoder::new(TransportKind::PaddedIntermediate, false);
    let mut calls = 0;
    let mut fill = |buf: &mut [u8]| {
        calls += 1;
        if calls == 1 {
            buf[0] = 0xf3; // low nibble 3 -> three bytes of padding
        } else {
            buf.fill(0xaa);
        }
    };
    let mut out = BytesMut::new();
    enc.encode(&[1, 2, 3, 4], &mut out, &mut fill).unwrap();
    assert_eq!(hex::encode(&out), "dddddddd0700000001020304aaaaaa");

    // Padding length always stays within 0..=15.
    for b in 0..=255u8 {
        let mut enc = FrameEncoder::new(TransportKind::PaddedIntermediate, true);
        let mut out = BytesMut::new();
        let mut first = true;
        enc.encode(&[0; 8], &mut out, &mut |buf: &mut [u8]| {
            if first {
                buf[0] = b;
                first = false;
            }
        })
        .unwrap();
        assert_eq!(out.len(), 4 + 8 + usize::from(b & 15));
    }
}

#[test]
fn encoder_rejects_unaligned_payload() {
    for kind in ALL {
        let mut enc = FrameEncoder::new(kind, false);
        let mut out = BytesMut::new();
        assert_eq!(
            enc.encode(&[0; 7], &mut out, &mut no_random()).unwrap_err(),
            TransportError::UnalignedPayload(7)
        );
        assert!(out.is_empty(), "{kind:?} wrote bytes on error");
    }
}

#[test]
fn roundtrip_all_codecs() {
    for kind in ALL {
        for len in [0usize, 4, 8, 64, 504, 508, 512, 1024, 70_000] {
            // Plain MTProto envelope so padded trimming recovers the exact payload.
            let mut payload = vec![0u8; 20 + len];
            payload[16..20].copy_from_slice(&(len as u32).to_le_bytes());
            for (i, b) in payload[20..].iter_mut().enumerate() {
                *b = (i * 7) as u8;
            }
            let mut enc = FrameEncoder::new(kind, true);
            let mut dec = FrameDecoder::new(kind, DEFAULT_MAX_FRAME_LEN);
            let mut wire = BytesMut::new();
            let mut fill = |buf: &mut [u8]| buf.fill(0x5c);
            enc.encode(&payload, &mut wire, &mut fill).unwrap();
            enc.encode(&payload, &mut wire, &mut fill).unwrap();
            for _ in 0..2 {
                let frame = dec.decode_buf(&mut wire).unwrap().unwrap();
                assert_eq!(
                    frame,
                    Frame::Payload(payload.clone().into()),
                    "{kind:?} {len}"
                );
            }
            assert!(wire.is_empty());
            assert_eq!(dec.decode_buf(&mut wire).unwrap(), None);
        }
    }
}

#[test]
fn byte_by_byte_arrival() {
    for kind in ALL {
        let payload: Vec<u8> = {
            // Non-zero auth key id: looks like an encrypted envelope.
            let mut p = vec![1u8; 8];
            p.extend_from_slice(&seq(600));
            p
        };
        let wire = server_frame(kind, &payload);
        let mut dec = FrameDecoder::new(kind, DEFAULT_MAX_FRAME_LEN);
        let mut buf = BytesMut::new();
        for (i, b) in wire.iter().enumerate() {
            assert_eq!(dec.decode_buf(&mut buf).unwrap(), None, "{kind:?} at {i}");
            buf.extend_from_slice(&[*b]);
        }
        let frame = dec.decode_buf(&mut buf).unwrap().unwrap();
        let Frame::Payload(got) = frame else {
            panic!("expected payload");
        };
        // Encrypted-looking envelope: the padded codec trims to 24 + 16k.
        let want = if kind == TransportKind::PaddedIntermediate {
            &payload[..24 + (payload.len() - 24) / 16 * 16]
        } else {
            &payload[..]
        };
        assert_eq!(&got[..], want, "{kind:?}");
    }
}

#[test]
fn full_unpack_errors() {
    // Short input.
    let mut dec = FrameDecoder::new(TransportKind::Full, DEFAULT_MAX_FRAME_LEN);
    assert_eq!(dec.decode(b"\0\x01\x02").unwrap(), None);

    // Bad CRC.
    let mut wire = server_frame(TransportKind::Full, &seq(128));
    let last = wire.len() - 1;
    wire[last] ^= 0xff;
    assert_eq!(
        dec.decode(&wire).unwrap_err(),
        TransportError::BadCrc {
            expected: 932_541_318,
            got: 3_365_237_638
        }
    );

    // Bad seq: second frame decoded by a fresh decoder.
    let mut enc = FrameEncoder::new(TransportKind::Full, true);
    encode(&mut enc, &seq(128));
    let second = encode(&mut enc, &seq(128));
    let mut dec = FrameDecoder::new(TransportKind::Full, DEFAULT_MAX_FRAME_LEN);
    assert_eq!(
        dec.decode(&second).unwrap_err(),
        TransportError::BadSeq {
            expected: 0,
            got: 1
        }
    );

    // Two at once, then a replay of the first is a seq error.
    let first = server_frame(TransportKind::Full, &seq(128));
    let mut both = first.clone();
    both.extend_from_slice(&first);
    let mut dec = FrameDecoder::new(TransportKind::Full, DEFAULT_MAX_FRAME_LEN);
    let Some(Decoded::Payload { consumed, range }) = dec.decode(&both).unwrap() else {
        panic!("expected payload");
    };
    assert_eq!(consumed, first.len());
    assert_eq!(&both[range], &seq(128)[..]);
    assert!(matches!(
        dec.decode(&both[consumed..]).unwrap_err(),
        TransportError::BadSeq { .. }
    ));

    // Length below the 12-byte minimum.
    let mut dec = FrameDecoder::new(TransportKind::Full, DEFAULT_MAX_FRAME_LEN);
    assert_eq!(
        dec.decode(&[8, 0, 0, 0, 0, 0, 0, 0]).unwrap_err(),
        TransportError::BadLength(8)
    );
}

#[test]
fn full_status_codes() {
    // len = seq = body = -429, as seen in the wild.
    let mut wire = Vec::new();
    for _ in 0..3 {
        wire.extend_from_slice(&(-429i32).to_le_bytes());
    }
    let mut dec = FrameDecoder::new(TransportKind::Full, DEFAULT_MAX_FRAME_LEN);
    for n in 0..12 {
        assert_eq!(dec.decode(&wire[..n]).unwrap(), None, "{n}");
    }
    assert_eq!(
        dec.decode(&wire).unwrap(),
        Some(Decoded::Status {
            consumed: 12,
            code: -429
        })
    );
    // A bare negative length followed by a non-negative word.
    let mut wire = (-404i32).to_le_bytes().to_vec();
    wire.extend_from_slice(&[0, 0, 0, 0]);
    let mut buf = BytesMut::from(&wire[..]);
    assert_eq!(dec.decode_buf(&mut buf).unwrap(), Some(Frame::Status(-404)));
    assert_eq!(buf.len(), 4);
    // Only four bytes before the peer hung up.
    assert_eq!(dec.decode_eof(&(-404i32).to_le_bytes()), Some(-404));
    assert_eq!(dec.decode_eof(&[1, 0, 0, 0]), None);
}

#[test]
fn status_frames_in_short_codecs() {
    for code in [-404i32, -429, -444] {
        // Abridged: one word.
        let mut wire = vec![1u8];
        wire.extend_from_slice(&code.to_le_bytes());
        let mut dec = FrameDecoder::new(TransportKind::Abridged, DEFAULT_MAX_FRAME_LEN);
        let mut buf = BytesMut::from(&wire[..]);
        assert_eq!(dec.decode_buf(&mut buf).unwrap(), Some(Frame::Status(code)));
        assert!(buf.is_empty());

        // Intermediate: length 4.
        let mut wire = 4u32.to_le_bytes().to_vec();
        wire.extend_from_slice(&code.to_le_bytes());
        let mut dec = FrameDecoder::new(TransportKind::Intermediate, DEFAULT_MAX_FRAME_LEN);
        let mut buf = BytesMut::from(&wire[..]);
        assert_eq!(dec.decode_buf(&mut buf).unwrap(), Some(Frame::Status(code)));

        // Padded: 4..20 bytes including padding.
        for pad in 0..16usize {
            let mut wire = ((4 + pad) as u32).to_le_bytes().to_vec();
            wire.extend_from_slice(&code.to_le_bytes());
            wire.extend(std::iter::repeat_n(0x77, pad));
            let mut dec =
                FrameDecoder::new(TransportKind::PaddedIntermediate, DEFAULT_MAX_FRAME_LEN);
            let mut buf = BytesMut::from(&wire[..]);
            assert_eq!(
                dec.decode_buf(&mut buf).unwrap(),
                Some(Frame::Status(code)),
                "{pad}"
            );
            assert!(buf.is_empty());
        }
    }
}

#[test]
fn oversize_frames_are_rejected_before_buffering() {
    let max = 1024;
    // Full: header announcing max + 4 bytes of payload.
    let mut dec = FrameDecoder::new(TransportKind::Full, max);
    let len = (max + 4 + 12) as u32;
    assert!(matches!(
        dec.decode(&len.to_le_bytes()).unwrap_err(),
        TransportError::FrameTooLarge { .. }
    ));
    // Exactly max is fine (needs more bytes).
    let len = (max + 12) as u32;
    assert_eq!(dec.decode(&len.to_le_bytes()).unwrap(), None);

    let mut dec = FrameDecoder::new(TransportKind::Abridged, max);
    assert!(matches!(
        dec.decode(&[0x7f, 0x01, 0x01, 0x00]).unwrap_err(),
        TransportError::FrameTooLarge { .. }
    ));
    assert_eq!(dec.decode(&[0x7f, 0x00, 0x01]).unwrap(), None);

    let mut dec = FrameDecoder::new(TransportKind::Intermediate, max);
    assert!(matches!(
        dec.decode(&((max + 1) as u32).to_le_bytes()).unwrap_err(),
        TransportError::FrameTooLarge { .. }
    ));
    let mut dec = FrameDecoder::new(TransportKind::PaddedIntermediate, max);
    assert_eq!(
        dec.decode(&((max + 15) as u32).to_le_bytes()).unwrap(),
        None
    );
    assert!(matches!(
        dec.decode(&((max + 16) as u32).to_le_bytes()).unwrap_err(),
        TransportError::FrameTooLarge { .. }
    ));

    // The default limit refuses the largest lengths the formats can express.
    let mut dec = FrameDecoder::new(TransportKind::Intermediate, DEFAULT_MAX_FRAME_LEN);
    assert!(dec.decode(&0x7fff_ffffu32.to_le_bytes()).is_err());
}

#[test]
fn malformed_headers() {
    let mut dec = FrameDecoder::new(TransportKind::Abridged, DEFAULT_MAX_FRAME_LEN);
    assert_eq!(
        dec.decode(&[0x80]).unwrap_err(),
        TransportError::BadHeader(0x80)
    );
    let mut dec = FrameDecoder::new(TransportKind::Intermediate, DEFAULT_MAX_FRAME_LEN);
    assert!(matches!(
        dec.decode(&(-404i32).to_le_bytes()).unwrap_err(),
        TransportError::BadLength(-404)
    ));
    assert_eq!(dec.decode_eof(&(-404i32).to_le_bytes()), Some(-404));
}

#[test]
fn padded_trimming() {
    // Plain envelope with every padding length.
    let mut plain = vec![0u8; 20 + 12];
    plain[16..20].copy_from_slice(&12u32.to_le_bytes());
    // Encrypted envelope: key id, msg key, 3 blocks.
    let mut encrypted = vec![0x42u8; 24 + 48];
    encrypted[0] = 1;
    for envelope in [plain, encrypted] {
        for pad in 0..16usize {
            let mut frame = envelope.clone();
            frame.extend(std::iter::repeat_n(0xcc, pad));
            assert_eq!(padded_payload_len(&frame), envelope.len(), "pad {pad}");
            // Idempotent.
            assert_eq!(padded_payload_len(&frame[..envelope.len()]), envelope.len());

            let mut wire = (frame.len() as u32).to_le_bytes().to_vec();
            wire.extend_from_slice(&frame);
            let mut dec =
                FrameDecoder::new(TransportKind::PaddedIntermediate, DEFAULT_MAX_FRAME_LEN);
            let mut buf = BytesMut::from(&wire[..]);
            assert_eq!(
                dec.decode_buf(&mut buf).unwrap(),
                Some(Frame::Payload(envelope.clone().into()))
            );
        }
    }
    // Garbage is passed through untouched.
    assert_eq!(padded_payload_len(&[1, 2, 3]), 3);
    let mut bogus = vec![0u8; 24];
    bogus[16..20].copy_from_slice(&1000u32.to_le_bytes());
    assert_eq!(padded_payload_len(&bogus), 24);
}

#[test]
fn tags() {
    for kind in ALL {
        if let Some(tag) = kind.obfuscation_tag() {
            assert_eq!(TransportKind::from_obfuscation_tag(tag), Some(kind));
        }
    }
    assert_eq!(TransportKind::Full.obfuscation_tag(), None);
    assert_eq!(TransportKind::from_obfuscation_tag([0; 4]), None);
    assert_eq!(TransportKind::Abridged.init_tag(), &[0xef]);
}

proptest! {
    #[test]
    fn decoders_never_panic(data in proptest::collection::vec(any::<u8>(), 0..2048), max in 0usize..4096) {
        for kind in ALL {
            let mut dec = FrameDecoder::new(kind, max);
            let mut buf = BytesMut::from(&data[..]);
            // Drain as many frames as the input yields.
            for _ in 0..64 {
                match dec.decode_buf(&mut buf) {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            let _ = dec.decode_eof(&buf);
        }
    }

    #[test]
    fn arbitrary_split_points(payload in proptest::collection::vec(any::<u8>(), 0..300), cut in any::<usize>()) {
        let mut payload = payload;
        payload.truncate(payload.len() / 4 * 4);
        for kind in [TransportKind::Full, TransportKind::Abridged, TransportKind::Intermediate] {
            let wire = server_frame(kind, &payload);
            let cut = cut % (wire.len() + 1);
            let mut dec = FrameDecoder::new(kind, DEFAULT_MAX_FRAME_LEN);
            let mut buf = BytesMut::from(&wire[..cut]);
            let early = dec.decode_buf(&mut buf).unwrap();
            if cut < wire.len() {
                prop_assert_eq!(early, None);
                buf.extend_from_slice(&wire[cut..]);
                let frame = dec.decode_buf(&mut buf).unwrap().unwrap();
                if payload.len() != 4 {
                    prop_assert_eq!(frame, Frame::Payload(payload.clone().into()));
                }
            } else if payload.len() != 4 {
                prop_assert_eq!(early, Some(Frame::Payload(payload.clone().into())));
            }
        }
    }
}
