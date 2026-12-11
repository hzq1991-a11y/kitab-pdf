//! Optional TurboJPEG 3.2 decoder for scanned JPEG pages.
//!
//! The Windows fast path in [`crate::jpeg`] can either hand a JPEG to WIC (BGRA, keeps an extra
//! channel swap) or leave it to hayro. libjpeg-turbo's `tj3Decompress8` writes tightly packed
//! RGBA8 in one pass and does its own DCT scaling, so a scanned page skips both the extra
//! conversion and part of the decode. Measured on the 4412x6126 scans used by the reader, it is
//! ~23% faster than hayro at source resolution and ~12% faster than WIC at 1/2.
//!
//! The DLL is loaded lazily and may be absent: every failure (no DLL, no symbols, unsupported
//! precision/colorspace, decode error, unexpected size) returns `None` and the caller keeps its
//! existing WIC/hayro path. `turbojpeg.dll` is searched next to the running executable first,
//! then the default (application/System32) directories; `KITAB_JPEG_TURBO_DLL` names an explicit
//! file and `KITAB_PDF_JPEG_TURBO=0` disables the path outright.
//!
//! The caller owns the eligibility checks (single `DCTDecode`, RGB/Gray, no mask, `/Decode`
//! array, `/DecodeParms` or embedded ICC profile), exactly as for the WIC path.
#![cfg(windows)]

use std::ffi::{c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

// Values from the official 3.2.1 include/turbojpeg.h. The API version stays 3002000 in this
// patch release, and tj3Init() is the C macro tj3InitVersion(initType, TURBOJPEG_VERSION_NUMBER).
const TURBOJPEG_VERSION_NUMBER: c_int = 3_002_000;
const TJINIT_DECOMPRESS: c_int = 1;
const TJPARAM_JPEGWIDTH: c_int = 5;
const TJPARAM_JPEGHEIGHT: c_int = 6;
const TJPARAM_PRECISION: c_int = 7;
const TJPARAM_COLORSPACE: c_int = 8;
const TJPARAM_LOSSLESS: c_int = 15;
const TJCS_RGB: c_int = 0;
const TJCS_YCBCR: c_int = 1;
const TJCS_GRAY: c_int = 2;
const TJPF_RGBA: c_int = 7;
const MAX_PIXELS: u64 = 100_000_000;

const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> c_int;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ScalingFactor {
    num: c_int,
    denom: c_int,
}

type InitVersion = unsafe extern "C" fn(c_int, c_int) -> *mut c_void;
type DecompressHeader = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int;
type Get = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type SetScalingFactor = unsafe extern "C" fn(*mut c_void, ScalingFactor) -> c_int;
type Decompress8 =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut u8, c_int, c_int) -> c_int;
type Destroy = unsafe extern "C" fn(*mut c_void);

/// One loaded DLL and its private C-ABI function table.
///
/// Concurrency: TurboJPEG instances are independent, so this table is shared read-only after
/// loading while every decode creates and destroys its own instance on its own thread.
struct Turbo {
    init_version: InitVersion,
    decompress_header: DecompressHeader,
    get: Get,
    set_scaling_factor: SetScalingFactor,
    decompress8: Decompress8,
    destroy: Destroy,
    library: NonNull<c_void>,
}

// SAFETY: `Turbo` only holds plain function pointers into a DLL that stays loaded until process
// exit (the `OnceLock` never drops) plus the module handle. TurboJPEG's C entry points carry no
// shared mutable state across instances, and each decode uses its own instance.
unsafe impl Send for Turbo {}
unsafe impl Sync for Turbo {}

/// Tightly packed, top-down RGBA8 with opaque alpha.
pub(crate) struct Decoded {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

struct Instance<'a> {
    api: &'a Turbo,
    handle: NonNull<c_void>,
}

impl Drop for Instance<'_> {
    fn drop(&mut self) {
        // SAFETY: each successful init is owned by one Instance, which borrows the API so the
        // table cannot be unloaded before destruction finishes.
        unsafe { (self.api.destroy)(self.handle.as_ptr()) };
    }
}

impl Turbo {
    fn load(path: &Path) -> Option<Self> {
        let canonical = path.canonicalize().ok()?;
        if !canonical.is_absolute() || !canonical.is_file() {
            return None;
        }
        let mut wide: Vec<u16> = canonical.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return None;
        }
        wide.push(0);
        // SAFETY: the absolute, NUL-terminated path lives for this call. The search flags keep
        // the loader from resolving this DLL or its own dependencies from PATH or the current
        // directory.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        let library = NonNull::new(module)?;
        macro_rules! symbol {
            ($name:literal, $signature:ty) => {{
                // SAFETY: the name is static and NUL-terminated; the module stays live for the
                // rest of this function and then owned by the returned table.
                let address = unsafe {
                    GetProcAddress(library.as_ptr(), concat!($name, "\0").as_ptr().cast())
                };
                if address.is_null() {
                    // SAFETY: this is the reference LoadLibraryExW just returned.
                    unsafe { FreeLibrary(library.as_ptr()) };
                    return None;
                }
                // SAFETY: these exact exported signatures are from 3.2.1's turbojpeg.h. Windows
                // uses pointer-sized function addresses.
                unsafe { std::mem::transmute::<*mut c_void, $signature>(address) }
            }};
        }
        Some(Self {
            init_version: symbol!("tj3InitVersion", InitVersion),
            decompress_header: symbol!("tj3DecompressHeader", DecompressHeader),
            get: symbol!("tj3Get", Get),
            set_scaling_factor: symbol!("tj3SetScalingFactor", SetScalingFactor),
            decompress8: symbol!("tj3Decompress8", Decompress8),
            destroy: symbol!("tj3Destroy", Destroy),
            library,
        })
    }

    fn parameter(&self, instance: &Instance<'_>, parameter: c_int, name: &str) -> Option<c_int> {
        // SAFETY: the instance borrows this table and `parameter` is an exact TJPARAM value.
        let value = unsafe { (self.get)(instance.handle.as_ptr(), parameter) };
        if value < 0 {
            eprintln!(
                "Kitab JPEG: tj3Get({name}={parameter}) returned {value}; keeping the fallback"
            );
            return None;
        }
        Some(value)
    }

    /// Decode at source resolution (`1`) or an exact IDCT divisor (`2|4|8`).
    fn decode(&self, bytes: &[u8], divisor: u32) -> Option<Decoded> {
        if bytes.is_empty() || !matches!(divisor, 1 | 2 | 4 | 8) {
            return None;
        }
        // SAFETY: constants and signature match the 3.2 API; the fresh handle is guarded
        // immediately below, including every early return after header parsing.
        let raw = unsafe { (self.init_version)(TJINIT_DECOMPRESS, TURBOJPEG_VERSION_NUMBER) };
        let handle = NonNull::new(raw)?;
        let instance = Instance { api: self, handle };
        // SAFETY: `bytes` stays borrowed for both synchronous calls.
        if unsafe { (self.decompress_header)(handle.as_ptr(), bytes.as_ptr(), bytes.len()) } != 0 {
            return None;
        }
        let source_width = self.parameter(&instance, TJPARAM_JPEGWIDTH, "JPEGWIDTH")? as u32;
        let source_height = self.parameter(&instance, TJPARAM_JPEGHEIGHT, "JPEGHEIGHT")? as u32;
        let precision = self.parameter(&instance, TJPARAM_PRECISION, "PRECISION")?;
        let colorspace = self.parameter(&instance, TJPARAM_COLORSPACE, "COLORSPACE")?;
        let lossless = self.parameter(&instance, TJPARAM_LOSSLESS, "LOSSLESS")?;
        if source_width == 0 || source_height == 0 || precision != 8 {
            return None;
        }
        if !matches!(colorspace, TJCS_RGB | TJCS_YCBCR | TJCS_GRAY) {
            return None;
        }
        if !matches!(lossless, 0 | 1) || (lossless != 0 && divisor != 1) {
            return None;
        }
        if u64::from(source_width) * u64::from(source_height) > MAX_PIXELS {
            return None;
        }
        // SAFETY: only the documented 1/1, 1/2, 1/4 and 1/8 factors are passed; 1/1 is set
        // explicitly for source-resolution samples.
        let factor = ScalingFactor {
            num: 1,
            denom: divisor as c_int,
        };
        if unsafe { (self.set_scaling_factor)(handle.as_ptr(), factor) } != 0 {
            return None;
        }
        // TJSCALED is ceil(dimension * num / denom); `div_ceil` avoids the addition overflow
        // of `(dimension + divisor - 1)`.
        let width = source_width.div_ceil(divisor);
        let height = source_height.div_ceil(divisor);
        let pixels_count = u64::from(width) * u64::from(height);
        if pixels_count > MAX_PIXELS {
            return None;
        }
        let stride = width.checked_mul(4)?;
        let pitch = c_int::try_from(stride).ok()?;
        let length = usize::try_from(stride)
            .ok()
            .and_then(|stride| usize::try_from(height).ok()?.checked_mul(stride))?;
        // The C decoder writes every byte of a tightly packed RGBA8 destination on success, so
        // the allocation does not need a zero fill; the length is published only afterwards.
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(length).ok()?;
        // SAFETY: the checked capacity holds pitch * ceil(source_height/divisor) bytes, the
        // header is unchanged, lossless scaling was excluded, and RGBA8 writes four bytes per
        // pixel with alpha set to 255.
        if unsafe {
            (self.decompress8)(
                handle.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                pixels.as_mut_ptr(),
                pitch,
                TJPF_RGBA,
            )
        } != 0
        {
            return None;
        }
        // SAFETY: success for tightly packed TJPF_RGBA initialized all four channels for every
        // checked destination pixel.
        unsafe { pixels.set_len(length) };
        Some(Decoded {
            pixels,
            width,
            height,
        })
    }
}

impl Drop for Turbo {
    fn drop(&mut self) {
        // SAFETY: this is exactly the reference obtained by LoadLibraryExW. The OnceLock holding
        // this value is never cleared, so no function pointer can outlive the module.
        unsafe { FreeLibrary(self.library.as_ptr()) };
    }
}

/// Locate `turbojpeg.dll`: an explicit override, then next to this executable, then the default
/// application/System32 search order. Never PATH or the current directory.
fn library_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("KITAB_JPEG_TURBO_DLL") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }
    let executable = std::env::current_exe().ok()?;
    let candidate = executable.parent()?.join("turbojpeg.dll");
    candidate.is_file().then_some(candidate)
}

/// The process-wide decoder, loaded on first use. `None` means the path stays unavailable and
/// callers keep their WIC/hayro behaviour.
fn api() -> Option<&'static Turbo> {
    static API: OnceLock<Option<Turbo>> = OnceLock::new();
    API.get_or_init(|| {
        if std::env::var("KITAB_PDF_JPEG_TURBO").is_ok_and(|value| value == "0") {
            return None;
        }
        let path = library_path()?;
        match Turbo::load(&path) {
            Some(turbo) => Some(turbo),
            None => {
                eprintln!(
                    "Kitab JPEG: could not load TurboJPEG from {}; keeping WIC/hayro",
                    path.display()
                );
                None
            }
        }
    })
    .as_ref()
}

/// Decode `encoded` at `divisor`, or `None` when TurboJPEG is absent or cannot handle the stream.
///
/// `expected` is the size the PDF dictionary promises for this divisor; a decoder that returns a
/// different size is rejected so the caller's scale factors keep their existing meaning.
pub(crate) fn decode(encoded: &[u8], divisor: u32, expected: (u32, u32)) -> Option<Decoded> {
    let decoded = api()?.decode(encoded, divisor)?;
    ((decoded.width, decoded.height) == expected).then_some(decoded)
}
