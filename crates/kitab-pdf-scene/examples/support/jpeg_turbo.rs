//! Diagnostic-only TurboJPEG 3.2.1 loader and RGBA8 decoder.
//!
//! The caller owns the PDF dictionary, mask, `/Decode`, and ICC eligibility checks.
//! Each decode creates a fresh instance, so scaling and failed-header state cannot
//! leak between samples. No function pointer or instance outlives its loaded DLL.
#![cfg(windows)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, NonNull};

// Values verified against the official 3.2.1 include/turbojpeg.h. The API version
// deliberately remains 3002000 in this patch release. tj3Init() is a C macro for
// tj3InitVersion(initType, TURBOJPEG_VERSION_NUMBER) in the 3.2 API.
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
    fn GetLastError() -> u32;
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
type GetErrorStr = unsafe extern "C" fn(*mut c_void) -> *mut c_char;
type GetErrorCode = unsafe extern "C" fn(*mut c_void) -> c_int;

struct Library(NonNull<c_void>);

impl Library {
    fn load(path: &Path) -> Result<Self, String> {
        let canonical = path
            .canonicalize()
            .map_err(|error| format!("canonicalize TurboJPEG DLL {}: {error}", path.display()))?;
        if !canonical.is_absolute() || !canonical.is_file() {
            return Err(format!(
                "TurboJPEG DLL must resolve to an absolute file path: {}",
                canonical.display()
            ));
        }
        let mut wide: Vec<u16> = canonical.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err("TurboJPEG DLL path contains an embedded NUL".into());
        }
        wide.push(0);
        // SAFETY: the absolute, NUL-terminated path remains live for this call.
        // These flags exclude the standard PATH/current-directory search order,
        // including when the loader resolves this DLL's dependencies.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        NonNull::new(module).map(Self).ok_or_else(|| {
            let code = unsafe { GetLastError() };
            format!(
                "LoadLibraryExW({}): Windows error {code}: {}",
                canonical.display(),
                std::io::Error::from_raw_os_error(code as i32)
            )
        })
    }

    fn symbol(&self, name: &'static [u8]) -> Result<*mut c_void, String> {
        // SAFETY: all callers supply a static, NUL-terminated ASCII symbol name;
        // this object owns a live module reference throughout the lookup.
        let address = unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr().cast()) };
        if address.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!(
                "GetProcAddress({}): Windows error {code}: {}",
                String::from_utf8_lossy(&name[..name.len() - 1]),
                std::io::Error::from_raw_os_error(code as i32)
            ));
        }
        Ok(address)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this is exactly the reference obtained by LoadLibraryExW.
        // Turbo's private fields prevent function pointers escaping this owner.
        unsafe { FreeLibrary(self.0.as_ptr()) };
    }
}

/// One loaded DLL and its private, C-ABI function table.
pub struct Turbo {
    init_version: InitVersion,
    decompress_header: DecompressHeader,
    get: Get,
    set_scaling_factor: SetScalingFactor,
    decompress8: Decompress8,
    destroy: Destroy,
    get_error_str: GetErrorStr,
    get_error_code: GetErrorCode,
    _library: Library,
}

/// Tightly packed, top-down RGBA8 with an opaque alpha channel.
pub struct Decoded {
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
        // SAFETY: each successful init is owned by one Instance, which borrows
        // the API so its DLL cannot be unloaded until destruction has finished.
        unsafe { (self.api.destroy)(self.handle.as_ptr()) };
    }
}

impl Turbo {
    pub fn load(path: &Path) -> Result<Self, String> {
        let library = Library::load(path)?;
        macro_rules! symbol {
            ($name:literal, $signature:ty) => {{
                let address = library.symbol(concat!($name, "\0").as_bytes())?;
                // SAFETY: these exact exported signatures are from 3.2.1's
                // turbojpeg.h. Windows uses pointer-sized function addresses.
                unsafe { std::mem::transmute::<*mut c_void, $signature>(address) }
            }};
        }
        // Library's Drop also releases the DLL if any required symbol is absent.
        Ok(Self {
            init_version: symbol!("tj3InitVersion", InitVersion),
            decompress_header: symbol!("tj3DecompressHeader", DecompressHeader),
            get: symbol!("tj3Get", Get),
            set_scaling_factor: symbol!("tj3SetScalingFactor", SetScalingFactor),
            decompress8: symbol!("tj3Decompress8", Decompress8),
            destroy: symbol!("tj3Destroy", Destroy),
            get_error_str: symbol!("tj3GetErrorStr", GetErrorStr),
            get_error_code: symbol!("tj3GetErrorCode", GetErrorCode),
            _library: library,
        })
    }

    fn failure(&self, handle: *mut c_void, operation: &str) -> String {
        // SAFETY: handle is either this call's live instance or NULL after a
        // failed global init. Copy the DLL-owned message before destroying it.
        let code = unsafe { (self.get_error_code)(handle) };
        let message = unsafe { (self.get_error_str)(handle) };
        let message = if message.is_null() {
            "no error message returned".into()
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        };
        let severity = match code {
            0 => "warning",
            1 => "fatal",
            _ => "unknown severity",
        };
        format!("{operation}: TurboJPEG {severity} ({code}): {message}")
    }

    fn parameter(
        &self,
        instance: &Instance<'_>,
        parameter: c_int,
        name: &str,
    ) -> Result<c_int, String> {
        // SAFETY: the instance borrows this API and the parameter is an exact
        // TJPARAM value. The caller validates its range before using it.
        let value = unsafe { (self.get)(instance.handle.as_ptr(), parameter) };
        if value < 0 {
            return Err(format!(
                "tj3Get({name}={parameter}) returned {value}; header value is unknown"
            ));
        }
        Ok(value)
    }

    /// Decode at source resolution (`1`) or at an exact IDCT divisor (`2|4|8`).
    ///
    /// An invalid header, codec warning, unsupported precision/colorspace, or
    /// allocation failure returns an error. A failed instance is never reused.
    pub fn decode(&self, bytes: &[u8], divisor: u32) -> Result<Decoded, String> {
        if bytes.is_empty() {
            return Err("TurboJPEG input is empty".into());
        }
        if !matches!(divisor, 1 | 2 | 4 | 8) {
            return Err(format!(
                "TurboJPEG divisor must be 1, 2, 4, or 8; got {divisor}"
            ));
        }
        // SAFETY: constants and signature match the 3.2 API. The fresh handle is
        // immediately guarded, including every early return after header parsing.
        let raw = unsafe { (self.init_version)(TJINIT_DECOMPRESS, TURBOJPEG_VERSION_NUMBER) };
        let handle = NonNull::new(raw)
            .ok_or_else(|| self.failure(ptr::null_mut(), "tj3InitVersion(1, 3002000)"))?;
        let instance = Instance { api: self, handle };
        // SAFETY: bytes stays borrowed for both synchronous calls; a nonempty
        // slice supplies exactly bytes.len() readable bytes.
        if unsafe { (self.decompress_header)(handle.as_ptr(), bytes.as_ptr(), bytes.len()) } != 0 {
            return Err(self.failure(handle.as_ptr(), "tj3DecompressHeader"));
        }
        let source_width = self.parameter(&instance, TJPARAM_JPEGWIDTH, "JPEGWIDTH")? as u32;
        let source_height = self.parameter(&instance, TJPARAM_JPEGHEIGHT, "JPEGHEIGHT")? as u32;
        let precision = self.parameter(&instance, TJPARAM_PRECISION, "PRECISION")?;
        let colorspace = self.parameter(&instance, TJPARAM_COLORSPACE, "COLORSPACE")?;
        let lossless = self.parameter(&instance, TJPARAM_LOSSLESS, "LOSSLESS")?;
        if source_width == 0 || source_height == 0 {
            return Err(format!(
                "TurboJPEG header has invalid dimensions {source_width}x{source_height}"
            ));
        }
        if precision != 8 {
            return Err(format!(
                "TurboJPEG diagnostic requires 8-bit samples; header precision is {precision}"
            ));
        }
        if !matches!(colorspace, TJCS_RGB | TJCS_YCBCR | TJCS_GRAY) {
            return Err(format!(
                "TurboJPEG diagnostic requires RGB(0), YCbCr(1), or Gray(2); header colorspace is {colorspace} (CMYK=3, YCCK=4)"
            ));
        }
        if !matches!(lossless, 0 | 1) {
            return Err(format!(
                "TurboJPEG header has invalid LOSSLESS value {lossless}"
            ));
        }
        if lossless != 0 && divisor != 1 {
            return Err(format!(
                "TurboJPEG cannot scale lossless JPEG; refusing divisor {divisor} to avoid an undersized destination"
            ));
        }
        let source_pixels = u64::from(source_width) * u64::from(source_height);
        if source_pixels > MAX_PIXELS {
            return Err(format!(
                "TurboJPEG source {source_width}x{source_height} has {source_pixels} pixels, exceeding limit {MAX_PIXELS}"
            ));
        }
        let factor = ScalingFactor {
            num: 1,
            denom: divisor as c_int,
        };
        // SAFETY: only the documented 1/1, 1/2, 1/4, and 1/8 factors are passed.
        // Always set 1/1 explicitly for source-resolution samples.
        if unsafe { (self.set_scaling_factor)(handle.as_ptr(), factor) } != 0 {
            return Err(self.failure(handle.as_ptr(), "tj3SetScalingFactor"));
        }
        // TJSCALED is ceil(dimension * num / denom), never integer truncation.
        // div_ceil avoids the addition overflow in (dimension + divisor - 1).
        let width = source_width.div_ceil(divisor);
        let height = source_height.div_ceil(divisor);
        let pixels_count = u64::from(width) * u64::from(height);
        if pixels_count > MAX_PIXELS {
            return Err(format!(
                "TurboJPEG destination {width}x{height} exceeds pixel limit {MAX_PIXELS}"
            ));
        }
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| format!("TurboJPEG RGBA stride overflow for width {width}"))?;
        let pitch = c_int::try_from(stride)
            .map_err(|_| format!("TurboJPEG RGBA stride {stride} exceeds C int"))?;
        let length = usize::try_from(stride)
            .ok()
            .and_then(|stride| usize::try_from(height).ok()?.checked_mul(stride))
            .ok_or_else(|| format!("TurboJPEG RGBA buffer size overflow for {width}x{height}"))?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(length)
            .map_err(|error| format!("allocate TurboJPEG RGBA buffer ({length} bytes): {error}"))?;
        // Keep length zero until C successfully fills every RGBA byte. The
        // reserved allocation is writable through the raw pointer, and errors
        // free it without ever exposing uninitialized bytes as a Rust slice.
        // SAFETY: the checked allocation holds pitch * ceil(source_height/divisor)
        // bytes, the header is unchanged, lossless scaling was excluded, and
        // RGBA8 writes exactly four bytes per pixel with alpha set to 255.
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
            return Err(self.failure(handle.as_ptr(), "tj3Decompress8(RGBA8)"));
        }
        // SAFETY: success for tightly packed TJPF_RGBA initializes all four
        // channels (including opaque alpha) for every checked destination pixel.
        unsafe { pixels.set_len(length) };
        Ok(Decoded {
            pixels,
            width,
            height,
        })
    }
}
