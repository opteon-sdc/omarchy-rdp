//! IMA ADPCM (`WAVE_FORMAT_DVI_ADPCM`) encoder: 4 bits per sample, a quarter
//! of the bandwidth of 16-bit PCM, decoded by every RDP client.

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107,
    118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963,
    1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894,
    6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];
const INDEX_STEP: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// Bytes per block for stereo; gives 1017 samples (~21 ms at 48 kHz) per block.
pub const BLOCK_ALIGN: u16 = 1024;

pub fn samples_per_block(block_align: u16, channels: u16) -> u16 {
    (block_align - 4 * channels) * 8 / (4 * channels) + 1
}

#[derive(Clone, Copy, Default)]
struct Channel {
    predictor: i32,
    index: i32,
}

impl Channel {
    fn encode(&mut self, sample: i16) -> u8 {
        let step = STEPS[self.index as usize];
        let mut diff = i32::from(sample) - self.predictor;
        let mut code = 0u8;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let mut delta = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= step >> 1 {
            code |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= step >> 2 {
            code |= 1;
            delta += step >> 2;
        }
        self.predictor = if code & 8 != 0 { self.predictor - delta } else { self.predictor + delta }.clamp(-32768, 32767);
        self.index = (self.index + INDEX_STEP[usize::from(code & 7)]).clamp(0, 88);
        code
    }
}

/// Encodes interleaved 16-bit PCM into whole IMA ADPCM blocks.
pub struct Encoder {
    channels: usize,
    samples_per_block: usize,
    state: Vec<Channel>,
}

impl Encoder {
    pub fn new(channels: u16, block_align: u16) -> Self {
        Self {
            channels: usize::from(channels),
            samples_per_block: usize::from(samples_per_block(block_align, channels)),
            state: vec![Channel::default(); usize::from(channels)],
        }
    }

    /// Interleaved samples (per channel) that make one block.
    pub fn frames_per_block(&self) -> usize {
        self.samples_per_block
    }

    /// `pcm` holds exactly one block's worth of interleaved samples.
    pub fn encode_block(&mut self, pcm: &[i16], out: &mut Vec<u8>) {
        let ch = self.channels;
        debug_assert_eq!(pcm.len(), self.samples_per_block * ch);
        // Header: the first sample verbatim, plus the step index, per channel.
        for (c, st) in self.state.iter_mut().enumerate() {
            st.predictor = i32::from(pcm[c]);
            out.extend_from_slice(&pcm[c].to_le_bytes());
            out.push(st.index as u8);
            out.push(0);
        }
        // Then groups of 8 samples per channel, 4 bytes each, low nibble first.
        for group in pcm[ch..].chunks_exact(8 * ch) {
            for c in 0..ch {
                for pair in 0..4 {
                    let lo = self.state[c].encode(group[(pair * 2) * ch + c]);
                    let hi = self.state[c].encode(group[(pair * 2 + 1) * ch + c]);
                    out.push(lo | (hi << 4));
                }
            }
        }
    }
}

#[cfg(test)]
pub fn decode_block(block: &[u8], channels: usize) -> Vec<i16> {
    let mut st: Vec<Channel> = (0..channels)
        .map(|c| Channel {
            predictor: i32::from(i16::from_le_bytes([block[c * 4], block[c * 4 + 1]])),
            index: i32::from(block[c * 4 + 2]),
        })
        .collect();
    let groups = (block.len() - 4 * channels) / (4 * channels);
    let mut out = vec![0i16; (1 + groups * 8) * channels];
    for c in 0..channels {
        out[c] = st[c].predictor as i16;
    }
    let decode = |s: &mut Channel, code: u8| {
        let step = STEPS[s.index as usize];
        let mut delta = step >> 3;
        if code & 4 != 0 {
            delta += step;
        }
        if code & 2 != 0 {
            delta += step >> 1;
        }
        if code & 1 != 0 {
            delta += step >> 2;
        }
        s.predictor = if code & 8 != 0 { s.predictor - delta } else { s.predictor + delta }.clamp(-32768, 32767);
        s.index = (s.index + INDEX_STEP[usize::from(code & 7)]).clamp(0, 88);
        s.predictor as i16
    };
    let data = &block[4 * channels..];
    for g in 0..groups {
        for c in 0..channels {
            for b in 0..4 {
                let byte = data[(g * channels + c) * 4 + b];
                let base = 1 + g * 8 + b * 2;
                out[base * channels + c] = decode(&mut st[c], byte & 0xF);
                out[(base + 1) * channels + c] = decode(&mut st[c], byte >> 4);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize, offset: usize) -> Vec<i16> {
        (offset..offset + frames)
            .flat_map(|i| {
                let t = i as f64 / 48000.0;
                let l = (t * 440.0 * std::f64::consts::TAU).sin() * 12000.0;
                let r = (t * 1234.0 * std::f64::consts::TAU).sin() * 8000.0;
                [l as i16, r as i16]
            })
            .collect()
    }

    #[test]
    fn blocks_decode_close_to_the_input() {
        assert_eq!(samples_per_block(BLOCK_ALIGN, 2), 1017);
        let mut enc = Encoder::new(2, BLOCK_ALIGN);
        let n = enc.frames_per_block();
        for round in 0..4 {
            let pcm = tone(n, round * n);
            let mut block = Vec::new();
            enc.encode_block(&pcm, &mut block);
            assert_eq!(block.len(), usize::from(BLOCK_ALIGN));
            let back = decode_block(&block, 2);
            assert_eq!(back.len(), pcm.len());
            let (mut sig, mut err) = (0f64, 0f64);
            for (a, b) in pcm.iter().zip(&back) {
                sig += f64::from(*a).powi(2);
                err += (f64::from(*a) - f64::from(*b)).powi(2);
            }
            let snr = 10.0 * (sig / err.max(1.0)).log10();
            // The first block starts from step index 0 and needs a few samples to adapt.
            assert!(snr > if round == 0 { 15.0 } else { 25.0 }, "round {round}: SNR {snr:.1} dB");
        }
    }

    /// Writes a WAV file for checking with an independent decoder:
    /// `ADPCM_WAV=/tmp/x.wav cargo test adpcm_wav -- --ignored && ffmpeg -i /tmp/x.wav ...`
    #[test]
    #[ignore]
    fn adpcm_wav() {
        let path = std::env::var("ADPCM_WAV").unwrap();
        let mut enc = Encoder::new(2, BLOCK_ALIGN);
        let n = enc.frames_per_block();
        let mut data = Vec::new();
        for b in 0..100 {
            enc.encode_block(&tone(n, b * n), &mut data);
        }
        let spb = samples_per_block(BLOCK_ALIGN, 2);
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&0x11u16.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&48000u32.to_le_bytes());
        fmt.extend_from_slice(&(48000 * u32::from(BLOCK_ALIGN) / u32::from(spb)).to_le_bytes());
        fmt.extend_from_slice(&BLOCK_ALIGN.to_le_bytes());
        fmt.extend_from_slice(&4u16.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&spb.to_le_bytes());
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&((4 + 8 + fmt.len() + 8 + data.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        wav.extend_from_slice(&fmt);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }
}
