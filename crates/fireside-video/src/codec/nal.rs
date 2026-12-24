//! The little that has to be known about H.264's Annex B format (units behind `0 0 1` start codes)
//! to even out what different graphics cards make.

/// Unit types.
const IDR: u8 = 5;
const SPS: u8 = 7;
const PPS: u8 = 8;
const FILLER: u8 = 12;

/// Each unit with its start code, in order, and its type.
fn units(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = start_code(rest)? + 3;
        let kind = rest.get(header)? & 0x1f;
        // A zero before the next start code is part of that.
        let end = start_code(&rest[header..]).map_or(rest.len(), |at| {
            let at = header + at;
            if rest[at - 1] == 0 { at - 1 } else { at }
        });
        let (unit, after) = rest.split_at(end);
        rest = after;
        Some((kind, unit))
    })
}

/// Where the next `0 0 1` is.
fn start_code(data: &[u8]) -> Option<usize> {
    let mut at = 0;
    while let Some(&third) = data.get(at + 2) {
        match third {
            // Can't be in any start code, so the next one begins after it.
            2.. => at += 3,
            1 if data[at] == 0 && data[at + 1] == 0 => return Some(at),
            1 => at += 3,
            0 => at += 1,
        }
    }
    None
}

/// Whether decoding can begin at this frame.
pub fn is_keyframe(data: &[u8]) -> bool {
    units(data).any(|(kind, _)| kind == IDR)
}

/// Makes a hardware encoder's frames as viewers expect them. Some leave out the parameter sets
/// that whoever joins at a later keyframe needs, and some pad with filler to use up the bitrate.
#[derive(Debug, Default)]
pub struct Tidy {
    parameters: Vec<u8>,
}

impl Tidy {
    /// The frame to send, and whether it's a keyframe.
    pub fn frame(&mut self, data: &[u8]) -> (Vec<u8>, bool) {
        let kinds = || units(data).map(|(kind, _)| kind);
        let keyframe = is_keyframe(data);
        let mut out = Vec::with_capacity(data.len() + self.parameters.len());
        if keyframe {
            if kinds().any(|kind| kind == SPS) {
                self.parameters.clear();
                for (_, unit) in units(data).filter(|(kind, _)| matches!(*kind, SPS | PPS)) {
                    self.parameters.extend_from_slice(unit);
                }
            } else {
                out.extend_from_slice(&self.parameters);
            }
        }
        for (_, unit) in units(data).filter(|(kind, _)| *kind != FILLER) {
            out.extend_from_slice(unit);
        }
        (out, keyframe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARAMETERS: [u8; 14] = [0, 0, 0, 1, 0x67, 9, 8, 0, 0, 0, 1, 0x68, 7, 6];

    #[test]
    fn finds_units_behind_either_start_code() {
        let data = [&PARAMETERS[..], &[0, 0, 1, 0x65, 0, 0, 3, 1, 5]].concat();
        let found: Vec<_> = units(&data).collect();
        assert_eq!(found.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(), [SPS, PPS, IDR]);
        assert_eq!(found[0].1, &PARAMETERS[..7]);
        assert_eq!(found.iter().map(|(_, unit)| *unit).collect::<Vec<_>>().concat(), data);
        assert_eq!(units(&[]).count() + units(&[0, 0, 1]).count() + units(&[1, 2, 3, 4]).count(), 0);
    }

    #[test]
    fn keyframes_always_carry_parameter_sets() {
        let mut tidy = Tidy::default();
        let first = [&PARAMETERS[..], &[0, 0, 0, 1, 0x65, 1]].concat();
        assert_eq!(tidy.frame(&first), (first.clone(), true));
        assert_eq!(tidy.frame(&[0, 0, 0, 1, 0x41, 2]), (vec![0, 0, 0, 1, 0x41, 2], false));
        assert_eq!(tidy.frame(&[0, 0, 0, 1, 0x65, 1]), (first, true));
    }

    #[test]
    fn filler_is_left_out() {
        let padded = [0, 0, 0, 1, 0x41, 2, 0, 0, 0, 1, 0x0c, 0xff, 0xff, 0x80, 0, 0, 1, 0x41, 3];
        assert_eq!(Tidy::default().frame(&padded), (vec![0, 0, 0, 1, 0x41, 2, 0, 0, 1, 0x41, 3], false));
    }
}
