//! Compare the Windows Imaging Component JPEG decoder (full and DCT-scaled) with `zune-jpeg` on
//! one encoded JPEG, to decide whether a WIC fast path is worth wiring into the scene decoder.
//!
//! `cargo run --release -p kitab-pdf-scene --example wic_jpeg_bench -- <file.jpg> [repeats]`

#[cfg(windows)]
fn main() {
    use std::time::Instant;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppRGBA,
        IWICBitmapSourceTransform, IWICImagingFactory, WICBitmapTransformRotate0,
        WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::core::{HSTRING, Interface};

    let path = std::env::args()
        .nth(1)
        .expect("usage: wic_jpeg_bench <file.jpg> [repeats]");
    let repeats: usize = std::env::args()
        .nth(2)
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let bytes = std::fs::read(&path).expect("read jpeg");

    // Decode via zune-jpeg, the decoder hayro-syntax uses for DCTDecode today.
    let mut zune_ms = Vec::new();
    for _ in 0..repeats {
        let start = Instant::now();
        let mut decoder =
            zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(&bytes[..]));
        let pixels = decoder.decode().expect("zune decode");
        let dims = decoder.dimensions().expect("zune dims");
        std::hint::black_box((&pixels, dims));
        zune_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .expect("WIC factory");
        let stream = factory.CreateStream().expect("wic stream");
        stream
            .InitializeFromFilename(&HSTRING::from(path.as_str()), 0x8000_0000)
            .expect("stream filename");
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .expect("wic decoder");
        let frame = decoder.GetFrame(0).expect("wic frame");
        let transform: IWICBitmapSourceTransform = frame.cast().expect("wic transform");
        let (mut source_w, mut source_h) = (0u32, 0u32);
        frame.GetSize(&mut source_w, &mut source_h).expect("size");
        println!("source {source_w}x{source_h}");

        for divisor in [1u32, 2, 4] {
            let mut width = (source_w / divisor).max(1);
            let mut height = (source_h / divisor).max(1);
            transform
                .GetClosestSize(&mut width, &mut height)
                .expect("closest size");
            let stride = width * 4;
            for (label, format) in [
                ("bgra", &GUID_WICPixelFormat32bppBGRA),
                ("rgba", &GUID_WICPixelFormat32bppRGBA),
            ] {
                let mut buffer = vec![0u8; (stride * height) as usize];
                let mut times = Vec::new();
                let mut ok = true;
                for _ in 0..repeats {
                    let start = Instant::now();
                    let result = transform.CopyPixels(
                        std::ptr::null(),
                        width,
                        height,
                        format,
                        WICBitmapTransformRotate0,
                        stride,
                        &mut buffer,
                    );
                    if result.is_err() {
                        ok = false;
                        break;
                    }
                    times.push(start.elapsed().as_secs_f64() * 1000.0);
                    std::hint::black_box((&buffer, buffer.len()));
                }
                if ok {
                    println!(
                        "wic divisor={divisor} {label} decoded={width}x{height} median={:.2} ms",
                        median(&mut times)
                    );
                } else {
                    println!("wic divisor={divisor} {label} unsupported");
                }
            }
        }
    }

    println!("zune-jpeg full median={:.2} ms", median(&mut zune_ms));
}

#[cfg(windows)]
fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[values.len() / 2]
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wic_jpeg_bench is Windows-only");
}
