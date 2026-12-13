//! Bind the pinned Blender build's KTX2 codec via its existing C ABI
//! (intern/ktx_bridge/intern/{encoder,decoder}.h). The codec takes filenames;
//! both directions use private temporary files, including for GLB images.
//!
//! The library is opened once per process: a per-image `dlopen` would keep every handle alive
//! until the last image and re-resolve the same symbols. Decoding is bounded by an aggregate
//! budget so a document cannot make the importer allocate gigabytes of float pixels before it
//! creates a single Blender image.
use super::Result;
use libloading::Library;
use std::{
    ffi::{CString, c_char, c_void},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

/// The handle of the bridge library, loaded on first use.
static CODEC: OnceLock<std::result::Result<Library, String>> = OnceLock::new();

/// Decoded RGBA floats one import may hold in total (512 MiB).
pub(super) const MAX_DECODE_BYTES: usize = 512 << 20;

fn load() -> std::result::Result<Library, String> {
    let lib = blender_sys::loaded_lib_path();
    let filename = format!(
        "{}bf_intern_ktx_bridge.{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_EXTENSION
    );
    let path = lib
        .parent()
        .ok_or("missing Blender library directory")?
        .join("lib")
        .join(filename);
    // SAFETY: the exact library from our Blender installation, never a
    // user-specified search path or a location relative to the model.
    match unsafe { Library::new(&path) } {
        Ok(library) => Ok(library),
        Err(error) => Err(format!("KTX codec {}: {error}", path.display())),
    }
}

pub(super) fn codec() -> Result<&'static Library> {
    match CODEC.get_or_init(load) {
        Ok(library) => Ok(library),
        Err(error) => Err(error.clone()),
    }
}

/// Whether this build ships a usable KTX2 bridge.
pub(super) fn available() -> bool {
    codec().is_ok()
}

/// Aggregate decoded-pixel budget of one import.
pub(super) struct Budget {
    used: AtomicUsize,
    limit: usize,
}

impl Budget {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    /// Take `bytes` from the budget, or refuse before the caller allocates anything.
    pub(super) fn charge(&self, bytes: usize) -> Result<()> {
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            let next = used
                .checked_add(bytes)
                .ok_or("decoded image budget overflowed")?;
            if next > self.limit {
                return Err(format!(
                    "decoded images exceed the {} MiB budget; decode this file without KTX2 textures or raise the limit",
                    self.limit >> 20
                ));
            }
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => used = actual,
            }
        }
    }

    pub(super) fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::AcqRel);
    }
}

fn path(p: &Path) -> Result<CString> {
    CString::new(p.to_str().ok_or("non-UTF8 temporary path")?).map_err(|e| e.to_string())
}
fn check(code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("KTX codec returned {code}"))
    }
}

type Decode = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> i32;
type Info = unsafe extern "C" fn(*mut c_void, *mut u32, *mut u32, *mut usize) -> i32;
type Pixels = unsafe extern "C" fn(*mut c_void, *mut f32, usize) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
type Encode =
    unsafe extern "C" fn(*const c_char, *const u8, u32, u32, u32, i32, i32, i32, i32) -> i32;

/// Decode a KTX2 file (or `bytes`, written to a private temporary file) into RGBA floats.
///
/// The caller charges `budget` before the pixel buffer exists; a failure releases it again, and
/// the caller releases it once Blender owns the pixels.
pub(super) fn decode(
    bytes: &[u8],
    source: Option<&Path>,
    budget: &Budget,
) -> Result<(u32, u32, Vec<f32>)> {
    let dir;
    let file = if let Some(source) = source {
        path(source)?
    } else {
        dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = dir.path().join("image.ktx2");
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        path(&file)?
    };
    let lib = codec()?;
    // SAFETY: signatures from decoder.h. The handle is only read on success,
    // is freed exactly once before unloading, and the byte length of the
    // destination is checked against the RGBA dimensions.
    unsafe {
        let decode = lib
            .get::<Decode>(b"decodeFromFile")
            .map_err(|e| e.to_string())?;
        let info = lib
            .get::<Info>(b"getImageInfo")
            .map_err(|e| e.to_string())?;
        let pixels = lib
            .get::<Pixels>(b"getImageDataFloat")
            .map_err(|e| e.to_string())?;
        let destroy = lib
            .get::<Destroy>(b"destroyTexture")
            .map_err(|e| e.to_string())?;
        let mut image = std::ptr::null_mut();
        check(decode(file.as_ptr(), &mut image))?;
        if image.is_null() {
            return Err("empty KTX texture".into());
        }
        let result = (|| {
            let (mut w, mut h, mut size) = (0, 0, 0);
            check(info(image, &mut w, &mut h, &mut size))?;
            if size == 0
                || (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|n| n.checked_mul(4))
                    != Some(size)
            {
                return Err("invalid KTX dimensions".into());
            }
            let bytes = size
                .checked_mul(4)
                .ok_or("decoded KTX image is too large")?;
            // Charged before the float buffer exists, so an oversized image never allocates.
            budget.charge(bytes)?;
            let mut data = vec![0f32; size];
            if let Err(error) = check(pixels(image, data.as_mut_ptr(), bytes)) {
                budget.release(bytes);
                return Err(error);
            }
            Ok((w, h, data))
        })();
        destroy(image);
        result
    }
}

pub(super) fn encode(source: &[u8], data: bool, quality: i32, level: i32) -> Result<Vec<u8>> {
    let mut image = image::load_from_memory(source)
        .map_err(|e| e.to_string())?
        .to_rgba8();
    if !image.width().is_multiple_of(4) || !image.height().is_multiple_of(4) {
        image = image::imageops::resize(
            &image,
            image.width().next_multiple_of(4),
            image.height().next_multiple_of(4),
            image::imageops::FilterType::Triangle,
        );
    }
    image::imageops::flip_vertical_in_place(&mut image);
    let lib = codec()?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let out = dir.path().join("image.ktx2");
    let filename = path(&out)?;
    // SAFETY: signature from encoder.h, nonempty RGBA8 image owns exactly
    // width*height*4 bytes and the private filename outlives the call.
    unsafe {
        let encode = lib
            .get::<Encode>(b"encodeToFile")
            .map_err(|e| e.to_string())?;
        check(encode(
            filename.as_ptr(),
            image.as_ptr(),
            image.width(),
            image.height(),
            4,
            quality.clamp(0, 100),
            data.into(),
            data.into(),
            level.clamp(0, 22),
        ))?;
    }
    std::fs::read(out).map_err(|e| e.to_string())
}
