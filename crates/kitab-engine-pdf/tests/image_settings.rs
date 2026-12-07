//! End-to-end sampling settings, cache revisions and shared-texture pixels.
#![cfg(windows)]
use kitab_core::{
    ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, Rendered, TilePx,
};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

fn request(scale: f32, tile: Option<TilePx>) -> RenderRequest {
    RenderRequest {
        page: 0,
        scale,
        rotation: 0,
        tile,
        generation: 0,
    }
}

/// A colour scan with alternating one-pixel red/blue bands, plus a gentle
/// vertical green gradient. The noninteger shrink ratio distinguishes all modes.
fn scan_pdf() -> std::path::PathBuf {
    let mut rgb = Vec::new();
    for y in 0..64 {
        for x in 0..128 {
            let pixel = if x % 2 == 0 {
                [255, y * 4, 0]
            } else {
                [0, y * 4, 255]
            };
            rgb.extend_from_slice(&pixel);
        }
    }
    let content = b"q 128 0 0 64 0 0 cm /Im Do Q";
    let mut image = format!("<< /Type /XObject /Subtype /Image /Width 128 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n", rgb.len()).into_bytes();
    image.extend(rgb);
    image.extend_from_slice(b"\nendstream");
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 128 64] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
        [format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(), content, b"\nendstream"].concat(),
        image,
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    let path =
        std::env::temp_dir().join(format!("kitab-image-settings-{}.pdf", std::process::id()));
    std::fs::write(&path, pdf).unwrap();
    path
}

fn shared(engine: &PdfSceneEngine, doc: u64, req: RenderRequest) -> (Vec<u8>, u32, u32) {
    let Rendered::Shared(page) = engine.render_shared(doc, req).unwrap().unwrap() else {
        panic!("sampling fixture must render through the GPU");
    };
    assert!(page.mask.is_none());
    (
        read_shared(page.handle, page.width, page.height),
        page.width,
        page.height,
    )
}

#[test]
fn cpu_gpu_settings_changes_invalidate_cache_and_area_tiles_match() {
    let path = scan_pdf();
    let engine = PdfSceneEngine::new();
    engine.warm_gpu();
    let (doc, _) = engine.open(&path, None).unwrap();
    let req = request(0.3125, None);
    let mut modes = Vec::new();
    let mut cpu_modes = Vec::new();
    for mode in [
        ImageScaling::Bilinear,
        ImageScaling::Area,
        ImageScaling::Nearest,
        ImageScaling::Bilinear,
    ] {
        engine.set_image_render_settings(ImageRenderSettings {
            decode: ImageDecodeQuality::Full,
            scaling: mode,
        });
        let before = engine.gpu_cache_hits();
        let (gpu, w, h) = shared(&engine, doc, req);
        assert_eq!(
            engine.gpu_cache_hits(),
            before,
            "settings revision must miss old GPU cache"
        );
        assert_eq!(shared(&engine, doc, req).0, gpu);
        assert_eq!(engine.gpu_cache_hits(), before + 1);
        let cpu = engine.render(doc, req).unwrap().unwrap();
        let mut difference = 0u64;
        for (a, b) in cpu.bgra.chunks_exact(4).zip(gpu.chunks_exact(4)) {
            difference += u64::from(a[0].abs_diff(b[2]))
                + u64::from(a[1].abs_diff(b[1]))
                + u64::from(a[2].abs_diff(b[0]));
        }
        // Bilinear and Area are well defined at a fractional shrink ratio. Nearest
        // is not: vello_cpu and vello GPU resolve a destination pixel that straddles
        // a source boundary to different neighbours (measured mean 6.3/255 here),
        // so it is checked for distinct output below rather than cross-backend
        // parity. Both are still crisp; only which pixel edge wins differs.
        if mode != ImageScaling::Nearest {
            assert!(
                (difference as f64) / f64::from(w * h * 3) < 1.5,
                "{mode:?}: CPU/GPU difference={difference}"
            );
        }
        modes.push(gpu);
        cpu_modes.push(cpu.bgra);
    }
    assert_ne!(
        modes[0], modes[1],
        "area must change undersampled scan pixels"
    );
    assert_ne!(modes[0], modes[2], "nearest must change scan pixels");
    assert_ne!(modes[1], modes[2]);
    assert_eq!(modes[0], modes[3], "restoring bilinear restores pixels");
    assert_ne!(
        cpu_modes[0], cpu_modes[1],
        "the CPU path must honour area as well"
    );
    assert_ne!(
        cpu_modes[0], cpu_modes[2],
        "the CPU path must honour nearest as well"
    );
    assert_eq!(
        cpu_modes[0], cpu_modes[3],
        "the CPU path must restore bilinear"
    );
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Full,
        scaling: ImageScaling::Area,
    });
    let (whole, width, _) = shared(&engine, doc, req);
    for tile in [
        TilePx {
            x: 0,
            y: 0,
            w: 13,
            h: 20,
        },
        TilePx {
            x: 13,
            y: 0,
            w: 27,
            h: 20,
        },
        TilePx {
            x: 7,
            y: 5,
            w: 19,
            h: 11,
        },
    ] {
        let (pixels, _, _) = shared(&engine, doc, request(req.scale, Some(tile)));
        for row in 0..tile.h {
            for col in 0..tile.w {
                let t = ((row * tile.w + col) * 4) as usize;
                let p = (((row + tile.y) * width + col + tile.x) * 4) as usize;
                assert_eq!(
                    &pixels[t..t + 4],
                    &whole[p..p + 4],
                    "tile={tile:?}, pixel=({col},{row})"
                );
            }
        }
    }
    assert_eq!(engine.gpu_readbacks(), 0);
    engine.close(doc);
}

/// Independently open the NT texture through D3D11, as the window does.
fn read_shared(handle: u64, width: u32, height: u32) -> Vec<u8> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::core::Interface;
    unsafe {
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .unwrap();
        let device: ID3D11Device = device.unwrap();
        let context: ID3D11DeviceContext = context.unwrap();
        let device1: ID3D11Device1 = device.cast().unwrap();
        let texture: ID3D11Texture2D = device1
            .OpenSharedResource1(HANDLE(handle as usize as *mut _))
            .unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        assert_eq!((desc.Width, desc.Height), (width, height));
        let staging = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut copy = None;
        device
            .CreateTexture2D(&staging, None, Some(&mut copy))
            .unwrap();
        let copy: ID3D11Texture2D = copy.unwrap();
        context.CopyResource(&copy, &texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .unwrap();
        let row = (width * 4) as usize;
        let mut bytes = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            bytes.extend_from_slice(std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                row,
            ));
        }
        context.Unmap(&copy, 0);
        bytes
    }
}
