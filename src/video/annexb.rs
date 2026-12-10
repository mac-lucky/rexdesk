//! H.264 and HEVC elementary streams in Annex B form (start codes), which is
//! what Moonlight hands over and what `ffmpeg -f h264/hevc` writes: splitting
//! into NAL units, telling parameter sets from slices, grouping NAL units into
//! access units, and the 4-byte length prefixes VideoToolbox wants instead.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// H.264 SPS / HEVC SPS.
    Sps,
    Pps,
    /// HEVC only.
    Vps,
    /// A coded slice; `first` when it starts a new picture.
    Slice {
        idr: bool,
        first: bool,
    },
    /// Access unit delimiter.
    Aud,
    Other,
}

impl Codec {
    pub fn kind(self, nal: &[u8]) -> Kind {
        match self {
            Codec::H264 => {
                let Some(&h) = nal.first() else { return Kind::Other };
                match h & 0x1f {
                    7 => Kind::Sps,
                    8 => Kind::Pps,
                    9 => Kind::Aud,
                    // first_mb_in_slice is ue(v); 0 encodes as a single 1 bit.
                    t @ (1 | 5) => Kind::Slice { idr: t == 5, first: nal.get(1).is_some_and(|b| b & 0x80 != 0) },
                    _ => Kind::Other,
                }
            }
            Codec::Hevc => {
                let Some(&h) = nal.first() else { return Kind::Other };
                match (h >> 1) & 0x3f {
                    32 => Kind::Vps,
                    33 => Kind::Sps,
                    34 => Kind::Pps,
                    35 => Kind::Aud,
                    // first_slice_segment_in_pic_flag is the first bit after the 2-byte header.
                    t @ 0..=31 => Kind::Slice { idr: (16..=21).contains(&t), first: nal.get(2).is_some_and(|b| b & 0x80 != 0) },
                    _ => Kind::Other,
                }
            }
        }
    }
}

/// The NAL units in `data`, without their start codes.
pub fn split(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|&n| n - 3).unwrap_or(data.len());
        // A 4-byte start code leaves one zero behind; trailing zeros are padding.
        while end > s && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&data[s..end]);
        }
    }
    out
}

/// Groups NAL units into access units (one picture each, with any parameter
/// sets that precede it).
pub fn access_units<'a>(codec: Codec, nals: &[&'a [u8]]) -> Vec<Vec<&'a [u8]>> {
    let mut out: Vec<Vec<&[u8]>> = Vec::new();
    let mut cur: Vec<&[u8]> = Vec::new();
    let mut has_slice = false;
    for &nal in nals {
        let starts_new = match codec.kind(nal) {
            Kind::Slice { first, .. } => first,
            Kind::Sps | Kind::Pps | Kind::Vps | Kind::Aud => true,
            Kind::Other => false,
        };
        if starts_new && has_slice {
            out.push(std::mem::take(&mut cur));
            has_slice = false;
        }
        if matches!(codec.kind(nal), Kind::Slice { .. }) {
            has_slice = true;
        }
        cur.push(nal);
    }
    if has_slice {
        out.push(cur);
    }
    out
}

/// Slices of an access unit as one AVCC / HVCC sample: each NAL unit prefixed
/// with its big-endian 4-byte length.
pub fn length_prefixed(codec: Codec, au: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(au.iter().map(|n| n.len() + 4).sum());
    for nal in au {
        if matches!(codec.kind(nal), Kind::Slice { .. }) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 0x88, 9, 0];
        let nals = split(&data);
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 0x88, 9][..]]);
    }

    #[test]
    fn classifies_h264_and_hevc() {
        assert_eq!(Codec::H264.kind(&[0x67]), Kind::Sps);
        assert_eq!(Codec::H264.kind(&[0x65, 0x88]), Kind::Slice { idr: true, first: true });
        assert_eq!(Codec::H264.kind(&[0x41, 0x40]), Kind::Slice { idr: false, first: false });
        assert_eq!(Codec::Hevc.kind(&[0x40, 0x01]), Kind::Vps);
        assert_eq!(Codec::Hevc.kind(&[0x26, 0x01, 0xaf]), Kind::Slice { idr: true, first: true });
        assert_eq!(Codec::Hevc.kind(&[0x02, 0x01, 0x40]), Kind::Slice { idr: false, first: false });
    }

    #[test]
    fn groups_access_units() {
        let sps: &[u8] = &[0x67, 1];
        let pps: &[u8] = &[0x68, 2];
        let idr_a: &[u8] = &[0x65, 0x88];
        let idr_b: &[u8] = &[0x65, 0x40]; // second slice of the same picture
        let p: &[u8] = &[0x41, 0x9a];
        let aus = access_units(Codec::H264, &[sps, pps, idr_a, idr_b, p, p]);
        assert_eq!(aus.len(), 3);
        assert_eq!(aus[0], vec![sps, pps, idr_a, idr_b]);
        assert_eq!(length_prefixed(Codec::H264, &aus[0]), vec![0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 2, 0x65, 0x40]);
    }
}
