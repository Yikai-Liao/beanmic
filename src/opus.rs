use libloading::{Library, Symbol};
use std::ffi::c_void;
type Create = unsafe extern "C" fn(i32, i32, *mut i32) -> *mut c_void;
type Decode = unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut f32, i32, i32) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
pub struct OpusStreamDecoder {
    _lib: Library,
    state: *mut c_void,
    decode: Decode,
    destroy: Destroy,
    sample_rate: i32,
    channels: i32,
    errors: u32,
}
impl OpusStreamDecoder {
    pub fn new(rate: u32, channels: u8) -> anyhow::Result<Self> {
        unsafe {
            let lib = Library::new("libopus.so.0").or_else(|_| Library::new("libopus.so"))?;
            let create: Symbol<Create> = lib.get(b"opus_decoder_create")?;
            let decode = *lib.get::<Decode>(b"opus_decode_float")?;
            let destroy = *lib.get::<Destroy>(b"opus_decoder_destroy")?;
            let mut err = 0;
            let state = create(rate as i32, channels as i32, &mut err);
            anyhow::ensure!(
                !state.is_null() && err == 0,
                "opus decoder create failed: {err}"
            );
            Ok(Self {
                _lib: lib,
                state,
                decode,
                destroy,
                sample_rate: rate as i32,
                channels: channels as i32,
                errors: 0,
            })
        }
    }
    pub fn decode(&mut self, raw: &[u8], gain: f32) -> Option<(Vec<f32>, f32)> {
        if raw.is_empty() || self.state.is_null() {
            return None;
        }
        let end = raw.iter().rposition(|b| *b != 0).map_or(1, |i| i + 1);
        let mut out = vec![0.; 2880 * self.channels as usize];
        let n = unsafe {
            (self.decode)(
                self.state,
                raw.as_ptr(),
                end as i32,
                out.as_mut_ptr(),
                2880,
                0,
            )
        };
        if n < 0 {
            self.errors += 1;
            if self.errors == 1 || self.errors.is_multiple_of(25) {
                unsafe { (self.destroy)(self.state) };
                self.state = std::ptr::null_mut();
                let mut err = 0;
                self.state = unsafe {
                    let create = *self._lib.get::<Create>(b"opus_decoder_create").ok()?;
                    create(self.sample_rate, self.channels, &mut err)
                };
                if err != 0 {
                    return None;
                }
            }
            return None;
        }
        self.errors = 0;
        out.truncate(n as usize * self.channels as usize);
        let mut peak: f32 = 0.;
        for x in &mut out {
            let v = (*x * gain).clamp(-1.0, 1.0);
            *x = v;
            peak = peak.max(v.abs());
        }
        Some((out, peak))
    }
}
impl Drop for OpusStreamDecoder {
    fn drop(&mut self) {
        if !self.state.is_null() {
            unsafe { (self.destroy)(self.state) }
        }
    }
}

unsafe impl Send for OpusStreamDecoder {}
