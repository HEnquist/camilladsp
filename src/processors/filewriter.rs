// CamillaDSP - A flexible tool for processing audio
// Copyright (C) 2026 Henrik Enquist
//
// This file is part of CamillaDSP.
//
// CamillaDSP is free software; you can redistribute it and/or modify it
// under the terms of either:
//
// a) the GNU General Public License version 3,
//    or
// b) the Mozilla Public License Version 2.0.
//
// You should have received copies of the GNU General Public License and the
// Mozilla Public License along with this program. If not, see
// <https://www.gnu.org/licenses/> and <https://www.mozilla.org/MPL/2.0/>.

use crate::CamillaFloat;
use crate::Res;
use crate::audiochunk::AudioChunk;
use crate::config;
use crate::processors::Processor;
use crate::utils::conversions::chunk_to_buffer_rawbytes_unlogged;
use crate::utils::stash::touched_vec;
use crate::utils::wavtools::write_wav_header;
use crossbeam_channel::{Receiver, Sender, bounded};
use crossbeam_queue::ArrayQueue;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub use camilladsp_schema::processors::filewriter::{
    TIMESTAMP_TOKEN, file_key, validate_file_writer,
};

// Keep each set of channel buffers together, ready for the next chunk.
type WriterStash = Arc<ArrayQueue<Vec<Vec<CamillaFloat>>>>;

#[derive(Clone)]
struct WriterSender {
    queue: Sender<AudioChunk>,
    stash: WriterStash,
}

pub struct FileWriter {
    name: String,
    config: config::FileWriterParameters,
    process_channels: Vec<usize>,
    tx: WriterSender,
    warned: bool,
}

/// Everything a writer thread was built from. A rebuilt pipeline reuses a
/// running writer only when this is unchanged, so renaming the processor
/// starts a new file, like any other change.
#[derive(Clone, Debug, PartialEq)]
struct WriterKey {
    name: String,
    params: config::FileWriterParameters,
    samplerate: usize,
    chunksize: usize,
}

struct PoolEntry {
    key: WriterKey,
    tx: WriterSender,
    handle: Option<thread::JoinHandle<()>>,
    used: bool,
}

/// The writer threads of a processing session, keyed on output file.
///
/// The pool outlives the pipelines built from it, so a FileWriter that is
/// unchanged by a config reload keeps its thread and its open file. A writer
/// that has to be replaced hands its thread to the replacement, which joins it
/// before opening the file.
#[derive(Default)]
pub struct WriterPool {
    entries: HashMap<PathBuf, PoolEntry>,
    retired: Vec<thread::JoinHandle<()>>,
}

impl WriterPool {
    /// Start a pipeline build. Writers the build does not ask for are retired
    /// by the following [`WriterPool::sweep`].
    pub fn start_build(&mut self) {
        for entry in self.entries.values_mut() {
            entry.used = false;
        }
    }

    /// Get a sender to the writer for these parameters, starting one if needed.
    fn sender(&mut self, key: WriterKey, nbr_channels: usize) -> WriterSender {
        let path =
            file_key(&key.params.filename).unwrap_or_else(|_| PathBuf::from(&key.params.filename));
        let predecessor = match self.entries.get_mut(&path) {
            Some(entry) if entry.key == key => {
                debug!(
                    "FileWriter processor '{}' reuses the writer for {}",
                    key.name, key.params.filename
                );
                entry.used = true;
                return entry.tx.clone();
            }
            Some(_) => self.entries.remove(&path).and_then(|entry| entry.handle),
            None => None,
        };
        let (tx, handle) = spawn_writer(key.clone(), nbr_channels, predecessor);
        self.entries.insert(
            path,
            PoolEntry {
                key,
                tx: tx.clone(),
                handle,
                used: true,
            },
        );
        tx
    }

    /// Let go of the writers the latest pipeline does not use.
    ///
    /// Call after the previous pipeline is dropped.
    pub fn sweep(&mut self) {
        let retired = &mut self.retired;
        self.entries.retain(|_, entry| {
            if entry.used {
                true
            } else {
                retired.extend(entry.handle.take());
                false
            }
        });
        retired.retain(|handle| !handle.is_finished());
    }

    /// Give all writers up to two seconds in total to drain their queues.
    ///
    /// Blocks, so call it off the real-time thread and after every pipeline
    /// built from this pool is dropped.
    pub fn join(mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        self.start_build();
        self.sweep();
        while !self.retired.is_empty() {
            if Instant::now() >= deadline {
                warn!("FileWriter shutdown timed out");
                break;
            }
            thread::sleep(Duration::from_millis(10));
            self.sweep();
        }
    }
}

fn writer_capacity(samplerate: usize, chunksize: usize) -> usize {
    (2 * samplerate).div_ceil(chunksize)
}

fn spawn_writer(
    key: WriterKey,
    nbr_channels: usize,
    predecessor: Option<thread::JoinHandle<()>>,
) -> (WriterSender, Option<thread::JoinHandle<()>>) {
    let capacity = writer_capacity(key.samplerate, key.chunksize);
    let (queue, rx) = bounded(capacity);
    // One extra set can be in use by the writer while the queue fills.
    let stash = Arc::new(ArrayQueue::new(capacity + 1));
    let tx = WriterSender {
        queue,
        stash: stash.clone(),
    };
    let name = key.name.clone();
    let handle = thread::Builder::new()
        .name(format!("FileWriter-{name}"))
        .spawn(move || {
            for _ in 0..=capacity {
                stash
                    .push(vec![touched_vec(key.chunksize); nbr_channels])
                    .unwrap();
            }
            if let Some(predecessor) = predecessor {
                let _ = predecessor.join();
            }
            if let Err(err) = write_loop(&key, rx, stash) {
                error!("FileWriter processor '{}' writer error: {}", key.name, err);
            }
        });
    match handle {
        Ok(handle) => (tx, Some(handle)),
        Err(err) => {
            error!(
                "FileWriter processor '{}' failed to spawn writer thread: {}",
                name, err
            );
            (tx, None)
        }
    }
}

/// Write chunks until every sender is dropped. The file is created on the first chunk.
fn write_loop(key: &WriterKey, rx: Receiver<AudioChunk>, stash: WriterStash) -> Res<()> {
    let name = &key.name;
    let params = &key.params;
    let mut file: Option<BufWriter<File>> = None;
    let mut bytes = Vec::new();
    for chunk in rx.iter() {
        if file.is_none() {
            let filename =
                resolve_timestamp(&params.filename, &mut flexi_logger::DeferredNow::new());
            info!("FileWriter processor '{name}' writing to {filename}");
            let mut f = BufWriter::new(File::create(&filename)?);
            if params.wav_header() {
                write_wav_header(&mut f, chunk.channels, params.format, key.samplerate)?;
            }
            file = Some(f);
        }
        bytes.resize(
            chunk.frames * chunk.channels * params.format.bytes_per_sample(),
            0,
        );
        let (valid_bytes, clipped, peak) =
            chunk_to_buffer_rawbytes_unlogged(&chunk, &mut bytes, &params.format);
        if clipped > 0 {
            warn!(
                "FileWriter processor '{}' clipped {} samples, peak +{:.2} dB ({:.1}%)",
                name,
                clipped,
                20.0 * peak.log10(),
                peak * 100.0
            );
        }
        file.as_mut().unwrap().write_all(&bytes[..valid_bytes])?;
        let _ = stash.push(chunk.waveforms);
    }
    if let Some(mut file) = file {
        file.flush()?;
    }
    debug!("FileWriter writer for '{}' done", params.filename);
    Ok(())
}

/// Replace the timestamp token with the local time, to the second.
fn resolve_timestamp(filename: &str, now: &mut flexi_logger::DeferredNow) -> String {
    if !filename.contains(TIMESTAMP_TOKEN) {
        return filename.to_string();
    }
    let stamp = now.format("%Y%m%d-%H%M%S").to_string();
    filename.replace(TIMESTAMP_TOKEN, &stamp)
}

impl FileWriter {
    /// Creates a FileWriter processor from a config struct.
    pub fn from_config(
        name: &str,
        config: config::FileWriterParameters,
        samplerate: usize,
        chunksize: usize,
        pool: &mut WriterPool,
    ) -> Self {
        debug!(
            "Creating FileWriter processor '{}', channels: {}, process_channels: {:?}, filename: {}, format: {}",
            name,
            config.channels,
            config.process_channels(),
            config.filename,
            config.format
        );
        let mut process_channels = config.process_channels();
        if process_channels.is_empty() {
            process_channels = (0..config.channels).collect();
        }
        let key = WriterKey {
            name: name.to_string(),
            params: config.clone(),
            samplerate,
            chunksize,
        };
        let tx = pool.sender(key, process_channels.len());
        FileWriter {
            name: name.to_string(),
            config,
            process_channels,
            tx,
            warned: false,
        }
    }
}

impl Processor for FileWriter {
    fn name(&self) -> &str {
        &self.name
    }

    /// Copy the selected channels of the input AudioChunk and queue them for writing.
    fn process_chunk(&mut self, input: &mut AudioChunk) {
        if self.tx.queue.is_full() {
            if !self.warned {
                warn!(
                    "FileWriter processor '{}' buffer overrun, dropping chunks",
                    self.name
                );
                self.warned = true;
            }
            return;
        }
        let Some(mut waveforms) = self.tx.stash.pop() else {
            // The writer may still be allocating its buffers.
            return;
        };
        for (waveform, channel) in waveforms.iter_mut().zip(&self.process_channels) {
            let source = &input.waveforms[*channel];
            if source.is_empty() {
                waveform.fill(0.0);
            } else {
                waveform.copy_from_slice(source);
            }
        }
        let chunk = AudioChunk::from(input, waveforms);
        match self.tx.queue.try_send(chunk) {
            Ok(()) => {
                let capacity = self.tx.queue.capacity().unwrap_or_default();
                if self.warned && self.tx.queue.len() * 2 <= capacity {
                    self.warned = false;
                }
            }
            // Only this thread sends, so after the check above an error means
            // the writer thread stopped, and it logged why.
            Err(err) => {
                let _ = self.tx.stash.push(err.into_inner().waveforms);
            }
        }
    }

    fn update_parameters(&mut self, config: config::Processor) {
        if let config::Processor::FileWriter {
            parameters: config, ..
        } = config
        {
            if config != self.config {
                panic!("FileWriter does not support parameter change.");
            }
        } else {
            // This should never happen unless there is a bug somewhere else
            panic!("Invalid config change!");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BinarySampleFormat;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_test_filename() -> String {
        let n = FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!(
                "camilladsp_file_writer_test_{}_{n}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn f32_config(filename: String) -> config::FileWriterParameters {
        config::FileWriterParameters {
            channels: 2,
            process_channels: None,
            filename,
            format: BinarySampleFormat::F32_LE,
            wav_header: Some(false),
        }
    }

    fn writer(config: config::FileWriterParameters, pool: &mut WriterPool) -> FileWriter {
        named_writer("test", config, pool)
    }

    fn named_writer(
        name: &str,
        config: config::FileWriterParameters,
        pool: &mut WriterPool,
    ) -> FileWriter {
        let writer = FileWriter::from_config(name, config, 48_000, 2, pool);
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer.tx.stash.len() < 3 {
            assert!(Instant::now() < deadline, "writer buffers not ready");
            thread::yield_now();
        }
        writer
    }

    fn stereo_chunk(left: [f64; 2], right: [f64; 2], valid_frames: usize) -> AudioChunk {
        let all = [left[0], left[1], right[0], right[1]];
        AudioChunk::new(
            vec![
                vec![left[0] as CamillaFloat, left[1] as CamillaFloat],
                vec![right[0] as CamillaFloat, right[1] as CamillaFloat],
            ],
            all.iter().copied().fold(f64::NEG_INFINITY, f64::max) as CamillaFloat,
            all.iter().copied().fold(f64::INFINITY, f64::min) as CamillaFloat,
            2,
            valid_frames,
        )
    }

    fn f32_bytes(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn writes_interleaved_raw_chunks_without_modifying_chunks() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut fw = writer(f32_config(filename.clone()), &mut pool);

        let mut c1 = stereo_chunk([0.25, -0.5], [0.75, -1.0], 2);
        let mut c2 = stereo_chunk([0.125, -0.25], [0.5, -0.75], 2);
        // A partial chunk writes its valid frames only.
        let mut c3 = stereo_chunk([1.0, -0.875], [0.0, 0.375], 1);

        fw.process_chunk(&mut c1);
        fw.process_chunk(&mut c2);
        fw.process_chunk(&mut c3);
        let stash = fw.tx.stash.clone();
        drop(fw);
        pool.join();
        assert_eq!(stash.len(), stash.capacity());

        assert_eq!(c1.waveforms[0], vec![0.25, -0.5]);
        assert_eq!(c1.waveforms[1], vec![0.75, -1.0]);
        assert_eq!(c2.waveforms[0], vec![0.125, -0.25]);
        assert_eq!(c2.waveforms[1], vec![0.5, -0.75]);
        assert_eq!(c3.waveforms[0], vec![1.0, -0.875]);
        assert_eq!(c3.waveforms[1], vec![0.0, 0.375]);

        let data = fs::read(&filename).unwrap();
        let expected = f32_bytes(&[0.25, 0.75, -0.5, -1.0, 0.125, 0.5, -0.25, -0.75, 1.0, 0.0]);
        assert_eq!(data, expected);
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn writes_only_process_channels_in_configured_order() {
        let filename = unique_test_filename();
        let mut config = f32_config(filename.clone());
        config.process_channels = Some(vec![1, 0]);
        let mut pool = WriterPool::default();
        let mut fw = writer(config, &mut pool);

        let mut chunk = stereo_chunk([0.25, -0.5], [0.75, -1.0], 2);

        fw.process_chunk(&mut chunk);
        drop(fw);
        pool.join();

        let data = fs::read(&filename).unwrap();
        assert_eq!(data, f32_bytes(&[0.75, 0.25, -1.0, -0.5]));
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn drops_chunk_when_channel_is_full() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut fw = writer(f32_config(filename.clone()), &mut pool);
        // Swap in a channel nobody reads.
        let (tx, rx) = bounded(2);
        fw.tx.queue = tx;

        let mut chunk = stereo_chunk([1.0, 2.0], [3.0, 4.0], 2);
        fw.process_chunk(&mut chunk);
        fw.process_chunk(&mut chunk);
        assert!(!fw.warned);
        fw.process_chunk(&mut chunk);
        assert!(fw.warned);
        assert_eq!(rx.len(), 2);

        // The writer catches up.
        fw.tx.stash.push(rx.recv().unwrap().waveforms).unwrap();
        fw.tx.stash.push(rx.recv().unwrap().waveforms).unwrap();
        fw.process_chunk(&mut chunk);
        assert!(!fw.warned);

        drop(fw);
        pool.join();
        assert!(!Path::new(&filename).exists());
    }

    #[test]
    fn writer_capacity_covers_two_seconds() {
        assert_eq!(writer_capacity(48_000, 64), 1500);
        assert_eq!(writer_capacity(48_000, 1024), 94);
    }

    #[test]
    fn timestamp_is_resolved_in_the_file_name() {
        let mut now = flexi_logger::DeferredNow::new();
        let expected = now.format("/tmp/cap_%Y%m%d-%H%M%S.wav").to_string();
        assert_eq!(
            resolve_timestamp("/tmp/cap_$timestamp$.wav", &mut now),
            expected
        );
        assert_eq!(resolve_timestamp("/tmp/cap.wav", &mut now), "/tmp/cap.wav");
    }

    #[test]
    fn update_parameters_panics_on_changed_config() {
        let filename = unique_test_filename();
        let config = f32_config(filename.clone());
        let mut config2 = f32_config(filename.clone());
        config2.channels = config.channels + 1;

        let mut pool = WriterPool::default();
        let mut fw = writer(config.clone(), &mut pool);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fw.update_parameters(config::Processor::FileWriter {
                description: None,
                parameters: config2,
            });
        }));
        assert!(result.is_err());

        drop(fw);
        pool.join();
    }

    #[test]
    fn unchanged_writer_survives_a_rebuild() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut old = writer(f32_config(filename.clone()), &mut pool);
        old.process_chunk(&mut stereo_chunk([0.25, -0.5], [0.75, -1.0], 2));

        // Build the new pipeline before dropping the old, as processing does.
        let mut new = writer(f32_config(filename.clone()), &mut pool);
        drop(old);
        pool.sweep();
        new.process_chunk(&mut stereo_chunk([0.125, -0.25], [0.5, -0.75], 2));
        drop(new);
        pool.join();

        let data = fs::read(&filename).unwrap();
        let expected = f32_bytes(&[0.25, 0.75, -0.5, -1.0, 0.125, 0.5, -0.25, -0.75]);
        assert_eq!(data, expected);
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn changed_writer_waits_for_its_predecessor() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut old = writer(f32_config(filename.clone()), &mut pool);
        old.process_chunk(&mut stereo_chunk([0.25, -0.5], [0.75, -1.0], 2));

        let mut config = f32_config(filename.clone());
        config.process_channels = Some(vec![1]);
        let mut new = writer(config, &mut pool);
        // The new writer gets data while the old one still holds the file.
        new.process_chunk(&mut stereo_chunk([0.125, -0.25], [0.5, -0.75], 2));
        drop(old);
        pool.sweep();
        drop(new);
        pool.join();

        // The old file is truncated, but only once the old writer is done with it.
        let data = fs::read(&filename).unwrap();
        assert_eq!(data, f32_bytes(&[0.5, -0.75]));
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn renamed_writer_starts_a_new_file() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut old = named_writer("before", f32_config(filename.clone()), &mut pool);
        old.process_chunk(&mut stereo_chunk([0.25, -0.5], [0.75, -1.0], 2));

        let mut new = named_writer("after", f32_config(filename.clone()), &mut pool);
        drop(old);
        pool.sweep();
        new.process_chunk(&mut stereo_chunk([0.125, -0.25], [0.5, -0.75], 2));
        drop(new);
        pool.join();

        let data = fs::read(&filename).unwrap();
        assert_eq!(data, f32_bytes(&[0.125, 0.5, -0.25, -0.75]));
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn dropped_writer_is_retired_and_joined() {
        let filename = unique_test_filename();
        let mut pool = WriterPool::default();
        let mut fw = writer(f32_config(filename.clone()), &mut pool);
        fw.process_chunk(&mut stereo_chunk([0.25, -0.5], [0.75, -1.0], 2));
        // A rebuild without this writer.
        pool.start_build();
        drop(fw);
        pool.sweep();
        assert!(pool.entries.is_empty());
        pool.join();

        let data = fs::read(&filename).unwrap();
        assert_eq!(data, f32_bytes(&[0.25, 0.75, -0.5, -1.0]));
        let _ = fs::remove_file(&filename);
    }

    #[test]
    fn writes_wav_header_when_enabled() {
        let filename = unique_test_filename();
        let mut config = f32_config(filename.clone());
        config.wav_header = Some(true);
        let mut pool = WriterPool::default();
        let mut fw = writer(config, &mut pool);
        fw.process_chunk(&mut stereo_chunk([0.25, -0.5], [0.75, -1.0], 2));
        drop(fw);
        pool.join();
        let data = fs::read(&filename).unwrap();
        assert!(data.starts_with(b"RIFF"));
        assert!(data.len() > 4 + 24 + 8);
        let _ = fs::remove_file(&filename);
    }
}
