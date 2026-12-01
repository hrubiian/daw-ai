//! Mono capture inference. Construct and prewarm off the audio thread.

#[cfg(feature = "nam")]
mod native {
    use std::{
        ffi::{c_char, c_void, CStr},
        ptr::NonNull,
    };

    const BLOCK: usize = 256;

    extern "C" {
        fn daw_nam_load(
            data: *const u8,
            length: usize,
            rate: u32,
            max_frames: i32,
            error: *mut c_char,
            error_length: usize,
        ) -> *mut c_void;
        fn daw_nam_latency(model: *const c_void) -> u32;
        fn daw_nam_process(model: *mut c_void, samples: *mut f32, frames: i32);
        fn daw_nam_free(model: *mut c_void);
    }

    pub struct NamModel {
        model: NonNull<c_void>,
        dc_pole: f32,
        previous_input: f32,
        previous_output: f32,
    }

    // The model is owned by one Rust value, with no thread affinity. Processing
    // requires mutable access and independent instances have independent state.
    unsafe impl Send for NamModel {}

    impl NamModel {
        pub const AVAILABLE: bool = true;

        pub fn load(bytes: &[u8], sample_rate: u32) -> anyhow::Result<Self> {
            let mut error = [0; 512];
            // The bridge borrows bytes only during load and owns the result.
            let model = unsafe {
                daw_nam_load(
                    bytes.as_ptr(),
                    bytes.len(),
                    sample_rate,
                    BLOCK as i32,
                    error.as_mut_ptr(),
                    error.len(),
                )
            };
            let Some(model) = NonNull::new(model) else {
                let message = unsafe { CStr::from_ptr(error.as_ptr()) };
                anyhow::bail!("{}", message.to_string_lossy());
            };
            Ok(Self {
                model,
                dc_pole: (-std::f32::consts::TAU * 5.0 / sample_rate as f32).exp(),
                previous_input: 0.0,
                previous_output: 0.0,
            })
        }

        pub fn latency_frames(&self) -> u32 {
            unsafe { daw_nam_latency(self.model.as_ptr()) }
        }

        pub fn process(&mut self, samples: &mut [f32]) {
            for block in samples.chunks_mut(BLOCK) {
                unsafe {
                    daw_nam_process(self.model.as_ptr(), block.as_mut_ptr(), block.len() as i32);
                }
                for sample in block {
                    let input = if sample.is_finite() { *sample } else { 0.0 };
                    let output = input - self.previous_input + self.dc_pole * self.previous_output;
                    self.previous_input = input;
                    self.previous_output = output;
                    *sample = output;
                }
            }
        }
    }

    impl Drop for NamModel {
        fn drop(&mut self) {
            unsafe { daw_nam_free(self.model.as_ptr()) };
        }
    }
}

#[cfg(feature = "nam")]
pub use native::NamModel;

#[cfg(not(feature = "nam"))]
pub struct NamModel(std::convert::Infallible);

#[cfg(not(feature = "nam"))]
impl NamModel {
    pub const AVAILABLE: bool = false;

    pub fn load(_: &[u8], _: u32) -> anyhow::Result<Self> {
        anyhow::bail!("this build has no NAM support; rebuild with --features nam")
    }

    pub fn latency_frames(&self) -> u32 {
        match self.0 {}
    }

    pub fn process(&mut self, _: &mut [f32]) {
        match self.0 {}
    }
}

#[cfg(all(test, feature = "nam"))]
mod tests {
    use super::NamModel;

    #[test]
    fn nam_processes_classic_and_a2_at_native_and_host_rates() {
        let samples: Vec<_> = (0..4096).map(|i| (i as f32 * 0.07).sin() * 0.1).collect();
        let examples = std::path::Path::new(env!("DAW_NAM_EXAMPLES"));
        for name in ["wavenet_a1_standard.nam", "A2.nam"] {
            let capture = std::fs::read(examples.join(name)).unwrap();
            for rate in [44_100, 48_000] {
                let mut model = NamModel::load(&capture, rate).unwrap();
                assert_eq!(model.latency_frames() == 0, rate == 48_000);
                let mut output = samples.clone();
                model.process(&mut output);
                assert!(output.iter().all(|sample| sample.is_finite()));
                assert!(output[1024..].iter().any(|sample| sample.abs() > 0.001));
                assert!(output
                    .iter()
                    .zip(&samples)
                    .any(|(wet, dry)| (wet - dry).abs() > 0.01));
                let mut other = NamModel::load(&capture, rate).unwrap();
                let mut fragmented = samples.clone();
                for chunk in fragmented.chunks_mut(63) {
                    other.process(chunk);
                }
                assert!(output
                    .iter()
                    .zip(&fragmented)
                    .all(|(a, b)| (a - b).abs() < 2e-4));
            }
        }
        assert!(NamModel::load(b"{}", 48_000).is_err());
    }
}
