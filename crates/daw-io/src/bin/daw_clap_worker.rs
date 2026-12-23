//! L6 / L7 · Out-of-process CLAP plugin worker binary.
//!
//! Spawned by `daw_io::plugin_worker::ProcessIsolatedClapWorker`. Loads a single
//! CLAP plugin instance in its own OS address space so plugin crashes or SIGKILL
//! never tear down the host DAW or interrupt other tracks.
//!
//! Wire protocol over stdin/stdout (little-endian):
//!   Init handshake (once at startup):
//!     Host -> Worker: u32 json_len + UTF-8 JSON `InitRequest`
//!     Worker -> Host: u8 status (1=ok, 0=err) + u32 payload_len + (state bytes | UTF-8 error)
//!   Per-block loop:
//!     Host -> Worker:
//!       u8 opcode:
//!         1 = Process: u32 frames + u32 ev_count + ev_count * 16B events + frames*4B left + frames*4B right
//!         2 = SaveState
//!         3 = Shutdown
//!     Worker -> Host:
//!       For Process: u8 status (1=ok) + u64 roundtrip_ns + frames*4B left + frames*4B right
//!       For SaveState: u8 has_state (0/1) + u32 len + state bytes

use daw_core::audio::clap::{ClapInstance, ClapSlotSpec};
use serde::Deserialize;
use std::io::{self, Read, Write};
use std::time::Instant;

const MAX_BLOCK_FRAMES: usize = 8192;
const MAX_EVENTS: usize = 256;

#[derive(Deserialize)]
struct InitRequest {
    uid: String,
    path: String,
    id: String,
    state: Option<Vec<u8>>,
    params: Vec<(u32, f64)>,
    sample_rate: u32,
    max_block: usize,
    enforce_trusted_path: bool,
}

fn read_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_f64(r: &mut impl Read) -> io::Result<f64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(f64::from_le_bytes(b))
}

fn write_f32_slice(w: &mut impl Write, buf: &[f32]) -> io::Result<()> {
    for &s in buf {
        w.write_all(&s.to_le_bytes())?;
    }
    Ok(())
}

fn read_f32_slice(r: &mut impl Read, buf: &mut [f32]) -> io::Result<()> {
    let mut b = [0u8; 4];
    for s in buf.iter_mut() {
        r.read_exact(&mut b)?;
        *s = f32::from_le_bytes(b);
    }
    Ok(())
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut r = io::BufReader::new(stdin.lock());
    let mut w = io::BufWriter::new(stdout.lock());

    let Ok(init_len) = read_u32(&mut r) else {
        return;
    };
    if init_len as usize > 4 * 1024 * 1024 {
        return;
    }
    let mut init_bytes = vec![0u8; init_len as usize];
    if r.read_exact(&mut init_bytes).is_err() {
        return;
    }
    let req: InitRequest = match serde_json::from_slice(&init_bytes) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("bad init request: {err}");
            let _ = w.write_all(&[0u8]);
            let _ = w.write_all(&(msg.len() as u32).to_le_bytes());
            let _ = w.write_all(msg.as_bytes());
            let _ = w.flush();
            return;
        }
    };

    let spec = ClapSlotSpec {
        uid: req.uid,
        path: req.path,
        id: req.id,
        state: req.state,
        params: req.params,
    };
    let max_block = req.max_block.clamp(16, MAX_BLOCK_FRAMES);

    let load_res = if req.enforce_trusted_path {
        ClapInstance::from_spec(&spec, req.sample_rate)
    } else {
        ClapInstance::load(&spec.path, &spec.id, req.sample_rate, max_block as u32).and_then(
            |mut inst| {
                if let Some(blob) = &spec.state {
                    inst.handle.load_state(blob)?;
                }
                if let Some(proc) = inst.processor.as_mut() {
                    for &(pid, val) in &spec.params {
                        proc.queue_param(pid, val);
                    }
                }
                Ok(inst)
            },
        )
    };

    let mut inst = match load_res {
        Ok(i) => i,
        Err(err) => {
            let msg = err.to_string();
            let _ = w.write_all(&[0u8]);
            let _ = w.write_all(&(msg.len() as u32).to_le_bytes());
            let _ = w.write_all(msg.as_bytes());
            let _ = w.flush();
            return;
        }
    };

    let initial_state = inst.handle.collect_state().unwrap_or_default();
    let _ = w.write_all(&[1u8]);
    let _ = w.write_all(&(initial_state.len() as u32).to_le_bytes());
    let _ = w.write_all(&initial_state);
    if w.flush().is_err() {
        return;
    }

    // Preallocate audio scratch buffers once for the lifetime of the child process.
    let mut left = vec![0.0f32; max_block];
    let mut right = vec![0.0f32; max_block];

    while let Ok(op) = read_u8(&mut r) {
        match op {
            1 => {
                // Process block
                let Ok(frames_u32) = read_u32(&mut r) else { break };
                let Ok(ev_count_u32) = read_u32(&mut r) else { break };
                let frames = (frames_u32 as usize).min(max_block);
                let ev_count = (ev_count_u32 as usize).min(MAX_EVENTS);
                for _ in 0..ev_count {
                    let Ok(kind) = read_u8(&mut r) else { return };
                    let Ok(a) = read_u8(&mut r) else { return };
                    let Ok(b) = read_u8(&mut r) else { return };
                    let Ok(_pad) = read_u8(&mut r) else { return };
                    let Ok(param_id) = read_u32(&mut r) else { return };
                    let Ok(val) = read_f64(&mut r) else { return };
                    if let Some(proc) = inst.processor.as_mut() {
                        match kind {
                            1 => proc.queue_note_on(a, b),
                            2 => proc.queue_note_off(a),
                            3 => proc.queue_param(param_id, val),
                            4 => proc.queue_all_notes_off(),
                            _ => {}
                        }
                    }
                }
                if read_f32_slice(&mut r, &mut left[..frames]).is_err() {
                    break;
                }
                if read_f32_slice(&mut r, &mut right[..frames]).is_err() {
                    break;
                }
                let t0 = Instant::now();
                if let Some(proc) = inst.processor.as_mut() {
                    proc.process(&mut left[..frames], &mut right[..frames]);
                }
                let ns = t0.elapsed().as_nanos() as u64;

                if w.write_all(&[1u8]).is_err()
                    || w.write_all(&ns.to_le_bytes()).is_err()
                    || write_f32_slice(&mut w, &left[..frames]).is_err()
                    || write_f32_slice(&mut w, &right[..frames]).is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
            2 => {
                // SaveState
                if let Some(bytes) = inst.handle.collect_state() {
                    if w.write_all(&[1u8]).is_err()
                        || w.write_all(&(bytes.len() as u32).to_le_bytes()).is_err()
                        || w.write_all(&bytes).is_err()
                        || w.flush().is_err()
                    {
                        break;
                    }
                } else if w.write_all(&[0u8]).is_err()
                    || w.write_all(&0u32.to_le_bytes()).is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
            _ => break,
        }
    }
}
