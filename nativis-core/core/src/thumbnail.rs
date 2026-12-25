use ffmpeg::{
    format::{self, Pixel},
    media::Type,
    software::scaling,
    util::frame::video::Video,
};
use ffmpeg_next as ffmpeg;
use std::path::Path;

const TW: u32 = 384;
const TH: u32 = 216;

pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn create_thumbnail(path: &Path) -> Result<Thumbnail, ffmpeg::Error> {
    let mut input = format::input(path)?;
    let stream = input
        .streams()
        .best(Type::Video)
        .ok_or(ffmpeg::Error::StreamNotFound)?;
    let index = stream.index();
    let mut decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?
        .decoder()
        .video()?;

    if input.duration() > 2_000_000 {
        input.seek(1_000_000, ..1_000_000)?;
    }

    // decode sampai dapat satu frame
    let mut frame = Video::empty();
    let mut have_frame = false;
    for (stream, packet) in input.packets() {
        if stream.index() != index {
            continue;
        }
        decoder.send_packet(&packet)?;
        if decoder.receive_frame(&mut frame).is_ok() {
            have_frame = true;
            break;
        }
    }
    if !have_frame {
        decoder.send_eof()?;
        decoder.receive_frame(&mut frame)?;
    }

    let (w, h) = (frame.width(), frame.height());
    let rasio = f64::max(TW as f64 / w as f64, TH as f64 / h as f64);
    let sw = ((w as f64 * rasio).ceil() as u32).max(TW);
    let sh = ((h as f64 * rasio).ceil() as u32).max(TH);

    let mut scaler = scaling::Context::get(
        frame.format(),
        w,
        h,
        Pixel::RGBA,
        sw,
        sh,
        scaling::Flags::BILINEAR,
    )?;
    let mut rgba = Video::empty();
    scaler.run(&frame, &mut rgba)?;

    let mut data = vec![0u8; (TW * TH * 4) as usize];
    let stride = rgba.stride(0);
    let x = ((sw - TW) / 2) as usize * 4;
    let y = ((sh - TH) / 2) as usize;
    let baris = TW as usize * 4;

    for (row, to) in data.chunks_exact_mut(baris).enumerate() {
        let start = (y + row) * stride + x;
        to.copy_from_slice(&rgba.data(0)[start..start + baris]);
    }

    Ok(Thumbnail {
        width: TW,
        height: TH,
        rgba: data,
    })
}
