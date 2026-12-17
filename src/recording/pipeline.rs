//! Spout 受信スレッドとエンコーダーへの書き込みを並行させるためのフレームバッファ循環。
//! 受信側は空きバッファを借り (`try_rent`)、書き込み待ちキューへ渡す (`submit`)。
//! 書き込みスレッドは書き終えたバッファを空きへ戻す。

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::i18n::tr;

/// 64 バイト境界に揃えたフレームバッファ。
pub struct FrameBuffer {
    pointer: *mut u8,
    length: usize,
}

// バッファは常に 1 つのスレッドだけが所有する (チャネルで受け渡す)。
unsafe impl Send for FrameBuffer {}

impl FrameBuffer {
    pub fn new(length: usize) -> Self {
        assert!(length > 0);
        let layout = Layout::from_size_align(length, 64).expect("invalid frame layout");
        let pointer = unsafe { alloc_zeroed(layout) };
        if pointer.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Self { pointer, length }
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.pointer
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.pointer, self.length) }
    }

    #[cfg(test)]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.pointer, self.length) }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.length
    }
}

impl Drop for FrameBuffer {
    fn drop(&mut self) {
        unsafe { dealloc(self.pointer, Layout::from_size_align_unchecked(self.length, 64)) };
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct WriteStatistics {
    pub written_frames: u64,
    pub write_seconds: f64,
}

type WriteResult = Result<WriteStatistics, String>;

pub struct FrameWritePipeline {
    available: Receiver<FrameBuffer>,
    returner: Sender<FrameBuffer>,
    ready: Option<Sender<FrameBuffer>>,
    failed: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    /// 書き終えたフレームの数 (書き込みが失敗しても、それまでの数が残る)
    written: Arc<std::sync::atomic::AtomicU64>,
    worker: Option<JoinHandle<WriteResult>>,
}

impl FrameWritePipeline {
    pub fn new<W>(buffer_length: usize, buffer_count: usize, mut write_frame: W) -> Self
    where
        W: FnMut(&[u8]) -> Result<(), String> + Send + 'static,
    {
        assert!(buffer_count >= 2);
        let (returner, available) = mpsc::channel::<FrameBuffer>();
        for _ in 0..buffer_count {
            returner.send(FrameBuffer::new(buffer_length)).expect("receiver alive");
        }
        let (ready, queue) = mpsc::channel::<FrameBuffer>();
        let failed = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));

        let written = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_written = written.clone();
        let worker_returner = returner.clone();
        let worker_failed = failed.clone();
        let worker_error = error.clone();
        let worker = std::thread::Builder::new()
            .name("4KVRC Frame Writer".into())
            .spawn(move || {
                let mut statistics = WriteStatistics::default();
                for buffer in queue {
                    let started = Instant::now();
                    let result = write_frame(buffer.as_slice());
                    let _ = worker_returner.send(buffer);
                    match result {
                        Ok(()) => {
                            statistics.write_seconds += started.elapsed().as_secs_f64();
                            statistics.written_frames += 1;
                            worker_written.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(message) => {
                            *worker_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(message.clone());
                            worker_failed.store(true, Ordering::SeqCst);
                            return Err(message);
                        }
                    }
                }
                Ok(statistics)
            })
            .expect("failed to start frame writer thread");

        Self { available, returner, ready: Some(ready), failed, error, written, worker: Some(worker) }
    }

    /// これまでに書き終えたフレームの数 (書き込みが失敗した後でも使える)。
    pub fn written_frames(&self) -> u64 {
        self.written.load(Ordering::SeqCst)
    }

    /// 空きバッファを借りる。書き込みスレッドが失敗していたらエラー。
    pub fn try_rent(&self) -> Result<Option<FrameBuffer>, String> {
        self.throw_if_failed()?;
        Ok(self.available.try_recv().ok())
    }

    pub fn submit(&self, buffer: FrameBuffer) -> Result<(), String> {
        self.throw_if_failed()?;
        match &self.ready {
            Some(ready) => ready.send(buffer).map_err(|_| tr!(
                ja: "映像フレームの書き込みキューが終了しています。",
                zh_hans: "视频帧写入队列已结束。",
                zh_hant: "影像畫面寫入佇列已結束。",
                ko: "영상 프레임 쓰기 대기열이 종료되었습니다.",
                en: "The video frame write queue has ended.",
            )),
            None => Err(tr!(
                ja: "映像フレームの書き込みキューが終了しています。",
                zh_hans: "视频帧写入队列已结束。",
                zh_hant: "影像畫面寫入佇列已結束。",
                ko: "영상 프레임 쓰기 대기열이 종료되었습니다.",
                en: "The video frame write queue has ended.",
            )),
        }
    }

    pub fn give_back(&self, buffer: FrameBuffer) {
        let _ = self.returner.send(buffer);
    }

    /// キュー済みのフレームを書き終えるまで、最大 `timeout` 待つ。間に合わなければ None (書き込みスレッドは残る)。
    pub fn complete_within(&mut self, timeout: std::time::Duration) -> Option<WriteResult> {
        self.ready.take();
        let deadline = Instant::now() + timeout;
        while self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Some(self.complete())
    }

    /// キュー済みのフレームを書き終えるまで待つ。
    pub fn complete(&mut self) -> WriteResult {
        self.ready.take();
        match self.worker.take() {
            Some(worker) => worker.join().unwrap_or_else(|_| Err(tr!(
                ja: "映像フレームの書き込みスレッドが異常終了しました。",
                zh_hans: "视频帧写入线程异常结束。",
                zh_hant: "影像畫面寫入執行緒異常結束。",
                ko: "영상 프레임 쓰기 스레드가 비정상 종료되었습니다.",
                en: "The video frame writer thread crashed.",
            ))),
            None => Err(tr!(
                ja: "映像フレームの書き込みは既に完了しています。",
                zh_hans: "视频帧写入已经完成。",
                zh_hant: "影像畫面寫入已經完成。",
                ko: "영상 프레임 쓰기가 이미 완료되었습니다.",
                en: "Writing video frames has already finished.",
            )),
        }
    }

    fn throw_if_failed(&self) -> Result<(), String> {
        if self.failed.load(Ordering::SeqCst) {
            let message = self.error.lock().unwrap_or_else(|p| p.into_inner()).clone();
            return Err(message.unwrap_or_else(|| tr!(
                ja: "映像フレームの書き込みに失敗しました。",
                zh_hans: "写入视频帧失败。",
                zh_hant: "寫入影像畫面失敗。",
                ko: "영상 프레임 쓰기에 실패했습니다.",
                en: "Writing video frames failed.",
            )));
        }
        Ok(())
    }
}

impl Drop for FrameWritePipeline {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.complete();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn keeps_frame_order_and_contents() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let sink = writes.clone();
        let mut pipeline = FrameWritePipeline::new(64, 3, move |frame| {
            std::thread::sleep(Duration::from_millis(5));
            sink.lock().unwrap().push(frame[0]);
            Ok(())
        });
        for value in 1..=12u8 {
            let mut buffer = loop {
                if let Some(buffer) = pipeline.try_rent().unwrap() {
                    break buffer;
                }
                std::thread::yield_now();
            };
            buffer.as_mut_slice().fill(value);
            pipeline.submit(buffer).unwrap();
        }
        let statistics = pipeline.complete().unwrap();
        assert_eq!(statistics.written_frames, 12);
        assert_eq!(*writes.lock().unwrap(), (1..=12).collect::<Vec<u8>>());
    }

    #[test]
    fn writer_failure_is_reported() {
        let mut pipeline = FrameWritePipeline::new(16, 2, |_| Err("boom".into()));
        let buffer = pipeline.try_rent().unwrap().unwrap();
        pipeline.submit(buffer).unwrap();
        let mut reported = false;
        for _ in 0..200 {
            if pipeline.try_rent().is_err() {
                reported = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(reported);
        assert_eq!(pipeline.complete().unwrap_err(), "boom");
    }

    #[test]
    fn buffers_are_aligned() {
        let mut buffer = FrameBuffer::new(1000);
        assert_eq!(buffer.as_mut_ptr() as usize % 64, 0);
        assert!(buffer.as_slice().iter().all(|&b| b == 0));
        assert_eq!(buffer.len(), 1000);
    }
}
