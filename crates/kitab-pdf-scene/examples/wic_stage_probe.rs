//! D91: real-PDF JPEG decoder and WIC factory diagnostics. Production unchanged.
//! PDF OUT.csv TURBO_DLL [limit=26] [cycles=2] [divisors=1,2]
#[cfg(windows)]
#[path = "../src/bitmap.rs"]
#[allow(dead_code)]
mod bitmap;
#[cfg(windows)]
#[path = "support/jpeg_turbo.rs"]
mod jpeg_turbo;

#[cfg(windows)]
fn main() {
    use kitab_pdf_scene::hayro_syntax::{Filter, Pdf, object::Name};
    use std::time::Instant;
    use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    let started = Instant::now();
    let args: Vec<_> = std::env::args().collect();
    assert!(
        args.len() >= 4,
        "PDF OUT.csv TURBO_DLL [limit=26] [cycles=2] [divisors=1,2]"
    );
    let limit: usize = args.get(4).map_or(26, |v| v.parse().unwrap());
    let cycles: usize = args.get(5).map_or(2, |v| v.parse().unwrap());
    let divisors: Vec<u32> = args
        .get(6)
        .map_or("1,2", String::as_str)
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    assert!(limit > 0 && cycles > 0 && divisors.iter().all(|d| [1, 2, 4, 8].contains(d)));
    println!(
        "D91 JPEG probe: {} limit={limit} cycles={cycles} divisors={divisors:?}",
        args[1]
    );
    let turbo =
        jpeg_turbo::Turbo::load(std::path::Path::new(&args[3])).expect("load official TurboJPEG");
    let pdf = Pdf::new(std::fs::read(&args[1]).unwrap()).unwrap();
    // Warm the existing conversion pool independently of either timed arm.
    std::hint::black_box(bitmap::rgba_from_owned_bgra(
        vec![0; 512 * 512 * 4],
        512,
        512,
    ));
    let mut csv = String::from(
        "stream,object,colorspace,divisor,group,cycle,arm,backend,width,height,bytes,setup_ms,header_ms,alloc_ms,decode_ms,convert_ms,teardown_ms,total_ms,max_diff,mae,p99,alpha_changed,changed_channels,ink_mae,hash\n",
    );
    let mut count = 0;
    let mut dct_count = 0;
    for object in pdf.objects() {
        let Some(stream) = object.into_stream() else {
            continue;
        };
        if stream.filters().as_slice() != [Filter::DctDecode] {
            continue;
        }
        dct_count += 1;
        let dict = stream.dict();
        let Some(colorspace) = dict.get::<Name<'_>>(b"ColorSpace") else {
            continue;
        };
        let colorspace: &[u8] = colorspace.as_ref();
        if ![b"DeviceGray".as_slice(), b"DeviceRGB"].contains(&colorspace) {
            continue;
        }
        if [
            b"Mask".as_slice(),
            b"SMask",
            b"SMaskInData",
            b"Decode",
            b"DecodeParms",
        ]
        .iter()
        .any(|key| dict.contains_key(key))
        {
            continue;
        }
        let encoded = stream.raw_data();
        if encoded
            .windows(b"ICC_PROFILE".len())
            .any(|window| window == b"ICC_PROFILE")
        {
            continue;
        }
        let colorspace = std::str::from_utf8(colorspace).unwrap();
        let width = dict.get::<u32>(b"Width").unwrap();
        let height = dict.get::<u32>(b"Height").unwrap();
        println!(
            "stream {count}: {:?}, {colorspace}, {width}x{height}, {} encoded bytes",
            stream.obj_id(),
            encoded.len()
        );
        // An outer apartment/retained factory keeps WIC loaded in all arms.
        // Its first-use cost is printed separately, not credited as a warm saving.
        let cold = Instant::now();
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let factory: IWICImagingFactory = unsafe {
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap()
        };
        let cold_setup = cold.elapsed().as_secs_f64() * 1000.0;
        for &divisor in &divisors {
            // Capability checks are outside clocks. Unsupported inputs keep the
            // existing product fallback and are not reported as candidate wins.
            let expected = (width.div_ceil(divisor), height.div_ceil(divisor));
            match turbo.decode(&encoded, divisor) {
                Ok(decoded) if (decoded.width, decoded.height) == expected => {}
                Ok(_) => {
                    println!("SKIP stream={count} divisor={divisor}: JPEG/PDF dimensions differ");
                    continue;
                }
                Err(error) => {
                    println!(
                        "SKIP stream={count} divisor={divisor}: TurboJPEG unsupported: {error}"
                    );
                    continue;
                }
            }
            if divisor > 1 {
                match wic_decode(&encoded, divisor, None) {
                    Some(decoded) if (decoded.width, decoded.height) == expected => {}
                    _ => {
                        println!(
                            "SKIP stream={count} divisor={divisor}: WIC BGRA unsupported or different dimensions; production falls back to hayro"
                        );
                        continue;
                    }
                }
            }
            for group in ["turbo", "factory"] {
                if group == "factory" && args.get(7).is_some_and(|value| value == "turbo") {
                    continue;
                }
                if group == "factory" && divisor == 1 {
                    continue;
                }
                let candidate = if group == "turbo" {
                    "turbo"
                } else {
                    "wic-cached"
                };
                let mut reference: Option<Vec<u8>> = None;
                let mut reference_size = None;
                for cycle in 0..cycles {
                    for (arm, backend) in ["baseline", candidate, candidate, "baseline"]
                        .into_iter()
                        .enumerate()
                    {
                        let sample = if backend == "turbo" {
                            let start = Instant::now();
                            let decoded = turbo.decode(&encoded, divisor).expect("turbo decode");
                            let total_ms = start.elapsed().as_secs_f64() * 1000.0;
                            Sample {
                                bytes: decoded.pixels.len(),
                                pixels: decoded.pixels,
                                width: decoded.width,
                                height: decoded.height,
                                stages: [0., 0., 0., total_ms, 0., 0.],
                                total_ms,
                            }
                        } else if divisor == 1 {
                            full_decode(&stream, width, height, colorspace == "DeviceGray")
                        } else {
                            wic_decode(
                                &encoded,
                                divisor,
                                (backend == "wic-cached").then_some(&factory),
                            )
                            .expect("WIC decode")
                        };
                        let dimensions = (sample.width, sample.height);
                        if let Some(size) = reference_size {
                            assert_eq!(size, dimensions, "decoder output dimensions differ")
                        }
                        let diff = reference.as_ref().map_or_else(Diff::default, |reference| {
                            compare(reference, &sample.pixels)
                        });
                        if group == "factory" {
                            assert_eq!(diff.max, 0, "factory reuse changes pixels")
                        }
                        assert_eq!(diff.alpha, 0, "alpha must stay opaque");
                        let hash = sample.pixels.iter().fold(0xcbf29ce484222325u64, |h, b| {
                            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
                        });
                        csv.push_str(&format!("{count},\"{:?}\",{colorspace},{divisor},{group},{cycle},{arm},{backend},{},{},{},{:.9},{:.9},{:.9},{:.9},{:.9},{:.9},{:.9},{},{:.9},{},{},{},{:.9},{hash:016x}\n", stream.obj_id(), sample.width, sample.height, sample.bytes, sample.stages[0], sample.stages[1], sample.stages[2], sample.stages[3], sample.stages[4], sample.stages[5], sample.total_ms, diff.max, diff.mae, diff.p99, diff.alpha, diff.changed, diff.ink_mae));
                        if reference.is_none() {
                            reference_size = Some(dimensions);
                            reference = Some(sample.pixels);
                        }
                    }
                }
            }
        }
        drop(factory);
        unsafe { CoUninitialize() };
        println!("stream {count}: cold apartment+factory {cold_setup:.4} ms");
        count += 1;
        if count == limit {
            break;
        }
    }
    std::fs::write(&args[2], csv).unwrap();
    println!(
        "D91 complete: {count} eligible / {dct_count} DCT streams, {:.2}s -> {}",
        started.elapsed().as_secs_f64(),
        args[2]
    );
}

#[derive(Default)]
struct Diff {
    max: u8,
    mae: f64,
    p99: usize,
    alpha: usize,
    changed: usize,
    ink_mae: f64,
}
fn compare(reference: &[u8], pixels: &[u8]) -> Diff {
    assert_eq!(reference.len(), pixels.len());
    let mut hist = [0u64; 256];
    let (mut sum, mut ink_sum, mut ink_count) = (0u64, 0u64, 0u64);
    let mut diff = Diff::default();
    for (a, b) in reference.chunks_exact(4).zip(pixels.chunks_exact(4)) {
        let ink = a[..3].iter().any(|c| *c < 220);
        diff.alpha += usize::from(a[3] != b[3]);
        for i in 0..3 {
            let d = a[i].abs_diff(b[i]);
            diff.max = diff.max.max(d);
            diff.changed += usize::from(d != 0);
            hist[d as usize] += 1;
            sum += u64::from(d);
            if ink {
                ink_sum += u64::from(d);
                ink_count += 1
            }
        }
    }
    let channels = (pixels.len() / 4 * 3) as u64;
    diff.mae = sum as f64 / channels.max(1) as f64;
    diff.ink_mae = ink_sum as f64 / ink_count.max(1) as f64;
    let mut cumulative = 0;
    diff.p99 = hist
        .iter()
        .position(|n| {
            cumulative += n;
            cumulative * 100 >= channels * 99
        })
        .unwrap_or(255);
    diff
}

#[cfg(windows)]
struct Sample {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    bytes: usize,
    stages: [f64; 6],
    total_ms: f64,
}

#[cfg(windows)]
fn full_decode(
    stream: &kitab_pdf_scene::hayro_syntax::object::Stream<'_>,
    width: u32,
    height: u32,
    gray: bool,
) -> Sample {
    use kitab_pdf_scene::hayro_syntax::object::stream::{ImageColorSpace, ImageDecodeParams};
    let start = std::time::Instant::now();
    let result = stream
        .decoded_image(&ImageDecodeParams {
            width,
            height,
            num_components: Some(if gray { 1 } else { 3 }),
            bpc: Some(8),
            ..Default::default()
        })
        .expect("hayro full JPEG");
    let info = result.image_data.as_ref().expect("image metadata");
    let (width, height) = (info.width, info.height);
    let decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    let conversion = std::time::Instant::now();
    let pixels = match info.color_space {
        Some(ImageColorSpace::Rgb) => bitmap::rgba_from_rgb(&result.data, width, height),
        Some(ImageColorSpace::Gray) => bitmap::rgba_from_luma(&result.data, width, height),
        _ => panic!("unsupported plain JPEG output"),
    };
    let convert = conversion.elapsed().as_secs_f64() * 1000.0;
    drop(result);
    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    Sample {
        bytes: pixels.len(),
        pixels,
        width,
        height,
        stages: [0., 0., 0., decode_ms, convert, 0.],
        total_ms,
    }
}

#[cfg(windows)]
fn wic_decode(
    encoded: &[u8],
    divisor: u32,
    cached: Option<&windows::Win32::Graphics::Imaging::IWICImagingFactory>,
) -> Option<Sample> {
    use std::time::Instant;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSourceTransform,
        IWICImagingFactory, WICBitmapTransformRotate0, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::core::Interface;
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    // Same WIC calls as production. Recreate streams/decoders even on cached arms.
    unsafe {
        let total = Instant::now();
        let mut apartment = Apartment(false);
        let fresh: Option<IWICImagingFactory> = if cached.is_none() {
            apartment.0 = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            Some(CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?)
        } else {
            None
        };
        let factory = cached.or(fresh.as_ref())?;
        let setup = total.elapsed().as_secs_f64() * 1000.0;
        let stage = Instant::now();
        let stream = factory.CreateStream().ok()?;
        stream.InitializeFromMemory(encoded).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let transform: IWICBitmapSourceTransform = frame.cast().ok()?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height).ok()?;
        width = (width / divisor).max(1);
        height = (height / divisor).max(1);
        transform.GetClosestSize(&mut width, &mut height).ok()?;
        if u64::from(width) * u64::from(height) > 100_000_000 {
            return None;
        }
        let header = stage.elapsed().as_secs_f64() * 1000.0;
        let stage = Instant::now();
        let stride = width.checked_mul(4)?;
        let bytes = usize::try_from(stride).ok()?.checked_mul(height as usize)?;
        let mut pixels = vec![0; bytes];
        let allocation = stage.elapsed().as_secs_f64() * 1000.0;
        let stage = Instant::now();
        transform
            .CopyPixels(
                std::ptr::null(),
                width,
                height,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapTransformRotate0,
                stride,
                &mut pixels,
            )
            .ok()?;
        let copy = stage.elapsed().as_secs_f64() * 1000.0;
        let stage = Instant::now();
        let pixels = bitmap::rgba_from_owned_bgra(pixels, width, height);
        let convert = stage.elapsed().as_secs_f64() * 1000.0;
        let stage = Instant::now();
        drop(transform);
        drop(frame);
        drop(decoder);
        drop(stream);
        drop(fresh);
        drop(apartment);
        let teardown = stage.elapsed().as_secs_f64() * 1000.0;
        let total_ms = total.elapsed().as_secs_f64() * 1000.0;
        Some(Sample {
            pixels,
            width,
            height,
            bytes,
            stages: [setup, header, allocation, copy, convert, teardown],
            total_ms,
        })
    }
}

#[cfg(not(windows))]
fn main() {
    panic!("D91 JPEG probe requires Windows")
}
