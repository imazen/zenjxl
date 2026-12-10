//! Emit an animation for independent timing inspection.
use zencodec::animation::FrameDuration;
use zencodec::encode::{AnimationFrameEncoder as _, EncodeJob as _, EncoderConfig as _, Fidelity};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os().nth(1).expect("output path required");
    let mut encoder = zenjxl::JxlEncoderConfig::new()
        .with_fidelity(Fidelity::Lossless)
        .job()
        .animation_frame_encoder()?;
    for index in 0..3 {
        let pixels = zenpixels::PixelBuf::from_typed::<rgb::Rgb<u8>>(
            vec![rgb::Rgb::new(index * 40, 20, 60); 16 * 16],
            16,
            16,
            zenpixels::PixelFormat::RGB8_SRGB,
        )?;
        encoder.push_frame(pixels.as_view(), FrameDuration::new(1, 30)?, None)?;
    }
    std::fs::write(path, encoder.finish(None)?.into_vec())?;
    Ok(())
}
