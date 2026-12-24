//! The little that has to be known about AV1's low-overhead format (a temporal unit is a row of
//! units, "OBUs", each with a header and its size) to pass it between encoders and decoders.
//! Nothing here fails on nonsense: it's just not a keyframe.

/// Unit types.
const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const FRAME: u8 = 6;
const PADDING: u8 = 15;

/// One unit.
struct Unit<'a> {
    kind: u8,
    /// With its header.
    whole: &'a [u8],
    payload: &'a [u8],
}

fn units(data: &[u8]) -> impl Iterator<Item = Unit<'_>> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = *rest.first()?;
        let mut at = 1 + usize::from(header & 4 != 0);
        let len = if header & 2 != 0 {
            // Up to 8 bytes, which don't fit a browser's `usize`.
            let mut said = 0;
            for shift in (0..56).step_by(7) {
                let byte = *rest.get(at)?;
                at += 1;
                said |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            usize::try_from(said).ok()?
        } else {
            // It says nothing, so it's all of the rest.
            rest.len().checked_sub(at)?
        };
        let (whole, after) = rest.split_at_checked(at.checked_add(len)?)?;
        rest = after;
        Some(Unit { kind: header >> 3 & 15, whole, payload: &whole[at..] })
    })
}

/// Whether decoding can begin at this temporal unit, given a sequence header.
pub fn is_keyframe(data: &[u8]) -> bool {
    // Its first three bits: shows an earlier frame again, and the type of a new one (0 for key).
    units(data)
        .find(|unit| matches!(unit.kind, FRAME | FRAME_HEADER))
        .is_some_and(|unit| unit.payload.first().is_some_and(|first| first >> 5 == 0))
}

/// The WebCodecs name of a keyframe's profile and level, from its sequence header. 8 bits a sample,
/// as everything Fireside sends.
pub fn codec_name(keyframe: &[u8]) -> Option<String> {
    let header = units(keyframe).find(|unit| unit.kind == SEQUENCE_HEADER)?.payload;
    let mut at = 0;
    let mut bits = |count: usize| {
        (0..count).try_fold(0u64, |value, _| {
            let bit = header.get(at / 8)? >> (7 - at % 8) & 1;
            at += 1;
            Some(value << 1 | u64::from(bit))
        })
    };
    let profile = bits(3)?;
    let _still_picture = bits(1)?;
    let (level, tier);
    if bits(1)? == 1 {
        // The short header of a still picture.
        (level, tier) = (bits(5)?, 0);
    } else {
        // Timing: only there to be passed over.
        if bits(1)? == 1 {
            bits(64)?;
            if bits(1)? == 1 {
                let mut zeros = 0;
                while bits(1)? == 0 {
                    zeros += 1;
                }
                bits(zeros)?;
            }
            if bits(1)? == 1 {
                bits(5 + 32 + 5 + 5)?;
            }
        }
        // Whether there's a display delay, how many operating points, and what's in the first.
        bits(1 + 5 + 12)?;
        level = bits(5)?;
        tier = if level > 7 { bits(1)? } else { 0 };
    }
    Some(format!("av01.{profile}.{level:02}{}.08", if tier == 1 { 'H' } else { 'M' }))
}

/// Makes an encoder's frames as viewers expect them: every keyframe with the sequence header that
/// whoever joins there needs, and no padding.
#[derive(Debug, Default)]
pub struct Tidy {
    sequence_header: Vec<u8>,
}

impl Tidy {
    /// The frame to send, and whether it's a keyframe.
    pub fn frame(&mut self, data: &[u8]) -> (Vec<u8>, bool) {
        let keyframe = is_keyframe(data);
        let header = units(data).find(|unit| unit.kind == SEQUENCE_HEADER);
        let mut out = Vec::with_capacity(data.len() + self.sequence_header.len());
        match header {
            Some(header) => self.sequence_header = header.whole.to_vec(),
            // A temporal delimiter would have to come first, but WebCodecs and Media Foundation
            // both do without one.
            None if keyframe => out.extend_from_slice(&self.sequence_header),
            None => {}
        }
        let prefixed = !out.is_empty();
        let kept = |unit: &Unit| unit.kind != PADDING && !(prefixed && unit.kind == TEMPORAL_DELIMITER);
        for unit in units(data).filter(kept) {
            out.extend_from_slice(unit.whole);
        }
        (out, keyframe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELIMITER: [u8; 2] = [0x12, 0];
    /// As NVIDIA's encoder makes it for 1080p60, and libaom for a small picture.
    const HEADER: [u8; 17] = [0x0a, 15, 0, 0, 0, 0x4a, 0xab, 0xbf, 0xc3, 0x7e, 0, 0x10, 0xcc, 0x81, 1, 3, 2];
    const SMALL: [u8; 13] = [0x0a, 11, 0, 0, 0, 4, 0x3c, 0xfe, 0xfc, 0xda, 0xf9, 0x80, 0x40];
    const KEY: [u8; 5] = [0x32, 3, 0x10, 1, 2];
    const DELTA: [u8; 5] = [0x32, 3, 0x30, 1, 2];

    #[test]
    fn keyframes_and_their_names_are_read_from_the_units() {
        let key = [&DELIMITER[..], &HEADER, &KEY].concat();
        assert!(is_keyframe(&key) && is_keyframe(&KEY));
        assert!(!is_keyframe(&[&DELIMITER[..], &DELTA].concat()));
        // Shows an earlier frame again.
        assert!(!is_keyframe(&[0x1a, 1, 0x80]));
        assert_eq!(codec_name(&key).as_deref(), Some("av01.0.09M.08"));
        assert_eq!(codec_name(&SMALL).as_deref(), Some("av01.0.00M.08"));
        assert_eq!(codec_name(&KEY), None);
    }

    #[test]
    fn keyframes_always_carry_the_sequence_header_and_padding_goes() {
        let mut tidy = Tidy::default();
        let first = [&DELIMITER[..], &HEADER, &KEY].concat();
        assert_eq!(tidy.frame(&first), (first.clone(), true));
        let padded = [&DELIMITER[..], &DELTA, &[0x7a, 2, 0, 0]].concat();
        assert_eq!(tidy.frame(&padded), ([&DELIMITER[..], &DELTA].concat(), false));
        assert_eq!(tidy.frame(&[&DELIMITER[..], &KEY].concat()), ([&HEADER[..], &KEY].concat(), true));
    }

    #[test]
    fn nonsense_is_no_keyframe() {
        for data in [
            &[][..],
            &[0x32],
            &[0x32, 0xff],
            &[0x32, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
            &[0x32, 9, 0x10],
        ] {
            assert!(!is_keyframe(data), "{data:?}");
            assert_eq!(codec_name(data), None);
            Tidy::default().frame(data);
        }
        for cut in 0..HEADER.len() {
            codec_name(&HEADER[..cut]);
        }
    }
}
