//! H.264 encoding (OpenH264, built from source) for the graphics pipeline's
//! AVC420 codec.

use anyhow::{Context as _, Result};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer};

/// H.264 codes whole 16×16 macroblocks.
pub fn coded_size((w, h): (u16, u16)) -> (u16, u16) {
    (w.div_ceil(16) * 16, h.div_ceil(16) * 16)
}

/// Size of the coded picture (and of the surface it is drawn on) for a
/// desktop: whole macroblocks with at least one spare column and row, because
/// IronRDP sizes an AVC420 frame's destination one pixel past its regions.
pub fn surface_size((w, h): (u16, u16)) -> (u16, u16) {
    coded_size((w.saturating_add(1).min(65520), h.saturating_add(1).min(65520)))
}

pub struct H264 {
    encoder: Encoder,
    size: (u16, u16),
    coded: (u16, u16),
    padded: Vec<u8>,
    yuv: YUVBuffer,
    out: Vec<u8>,
}

impl H264 {
    pub fn new(size: (u16, u16), fps: u32, bitrate_kbps: u32) -> Result<Self> {
        let config = EncoderConfig::new()
            // Camera mode: ~40% faster and smaller than screen-content mode here;
            // text sharpness comes back with the lossless refresh when idle.
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            // Lets the encoder hold the bitrate by skipping frames under heavy
            // motion; a skipped frame is simply retried on the next tick.
            .skip_frames(true)
            // Keyframes only when (re)starting; the link is reliable (TCP).
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            // Bounded blur during big changes; refined losslessly when idle.
            .qp(QpRange::new(12, 38))
            .complexity(Complexity::Low)
            .num_threads(0);
        let encoder =
            Encoder::with_api_config(OpenH264API::from_source(), config).context("starting the H.264 encoder")?;
        let coded = surface_size(size);
        let (cw, ch) = (usize::from(coded.0), usize::from(coded.1));
        Ok(Self {
            encoder,
            size,
            coded,
            padded: vec![0; cw * ch * 4],
            yuv: YUVBuffer::new(cw, ch),
            out: Vec::new(),
        })
    }

    /// Encodes one frame (`size`, tightly packed BGRX) to an Annex B bitstream.
    /// Empty if the encoder skipped the frame to stay within the bitrate.
    pub fn encode(&mut self, frame: &[u8]) -> Result<&[u8]> {
        let (w, h) = (usize::from(self.size.0), usize::from(self.size.1));
        let (cw, ch) = (usize::from(self.coded.0), usize::from(self.coded.1));
        if (w, h) == (cw, ch) {
            self.yuv.read_bgra8(BgraSliceU8::new(frame, (cw, ch)));
        } else {
            for y in 0..h {
                self.padded[y * cw * 4..(y * cw + w) * 4].copy_from_slice(&frame[y * w * 4..(y + 1) * w * 4]);
            }
            self.yuv.read_bgra8(BgraSliceU8::new(&self.padded, (cw, ch)));
        }
        let bitstream = self.encoder.encode(&self.yuv).context("H.264 encoding failed")?;
        self.out.clear();
        bitstream.write_vec(&mut self.out);
        Ok(&self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;

    #[test]
    fn encodes_decodable_frames() {
        let size = (1470u16, 923u16);
        assert_eq!(surface_size(size), (1472, 928));
        assert_eq!(surface_size((1920, 1080)), (1936, 1088));
        let mut enc = H264::new(size, 30, 8000).unwrap();
        let mut dec = Decoder::new().unwrap();
        let (w, h) = (usize::from(size.0), usize::from(size.1));
        let mut frame: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i / w % 256) as u8, 90, 255]).collect();

        for round in 0..5 {
            for y in 300..400 {
                for x in 200 + round * 20..400 + round * 20 {
                    frame[(y * w + x) * 4..(y * w + x) * 4 + 3].copy_from_slice(&[255, 255, 255]);
                }
            }
            let start = std::time::Instant::now();
            let bits = enc.encode(&frame).unwrap().to_vec();
            eprintln!("frame {round}: {} bytes in {:?}", bits.len(), start.elapsed());
            assert_eq!(&bits[..4], &[0, 0, 0, 1], "Annex B start code");
            let yuv = dec.decode(&bits).unwrap().expect("a picture");
            assert_eq!(yuv.dimensions(), (1472, 928));
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// `H264_BENCH=a.bgra,b.bgra cargo test --release h264_bench -- --ignored --nocapture`
    /// (1470x923 raw BGRA frames, alternated to simulate scrolling/switching).
    #[test]
    #[ignore]
    fn h264_bench() {
        let files: Vec<Vec<u8>> =
            std::env::var("H264_BENCH").unwrap().split(',').map(|p| std::fs::read(p).unwrap()).collect();
        for threads in [0u16, 1, 4] {
            let mut enc = H264::new((1470, 923), 30, 8000).unwrap();
            enc.encoder = Encoder::with_api_config(
                OpenH264API::from_source(),
                EncoderConfig::new()
                    .usage_type(UsageType::CameraVideoRealTime)
                    .rate_control_mode(RateControlMode::Bitrate)
                    .bitrate(BitRate::from_bps(8_000_000))
                    .max_frame_rate(FrameRate::from_hz(30.0))
                    .skip_frames(false)
                    .qp(QpRange::new(12, 38))
                    .complexity(Complexity::Low)
                    .num_threads(threads),
            )
            .unwrap();
            let mut total = std::time::Duration::ZERO;
            let mut bytes = 0;
            for i in 0..10 {
                let t = std::time::Instant::now();
                bytes += enc.encode(&files[i % files.len()]).unwrap().len();
                if i > 0 {
                    total += t.elapsed();
                }
            }
            eprintln!("threads={threads}: {:?}/frame, {} KB avg", total / 9, bytes / 10 / 1024);
        }
    }
}
