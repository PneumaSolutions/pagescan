//! The WIA driver writes into a bounded seekable stream. Enforce the bound at
//! every write/resize, rather than relying on driver progress notifications.
use crate::MAXIMUM_PAGE_BYTES as MAXIMUM_BYTES;
use std::{
    ffi::c_void,
    io::{Cursor, Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};
use windows::{
    Win32::System::Com::*,
    core::{Error, HRESULT, Ref, Result, implement},
};

/// What a driver wrote into one stream.
#[derive(Default)]
pub struct Page {
    pub bytes: Cursor<Vec<u8>>,
    /// Set by `Write` only: a driver may size a stream with `SetSize` before writing, and an empty tray must not look
    /// like a partial page.
    pub written: bool,
}

pub type PageBuffer = Arc<Mutex<Page>>;

/// A stream from [`create`], which may be kept in state shared with other threads.
#[derive(Clone)]
pub struct SharedStream(pub IStream);

// SAFETY: the stream is a `BoundedStream`, a Rust object whose only state is behind a mutex and which has no tie to
// the apartment it was made in, so it can be used, and released, from any thread.
unsafe impl Send for SharedStream {}
fn invalid() -> Error {
    Error::new(
        HRESULT(0x80070057u32 as i32),
        "Invalid or oversized scanner stream operation.",
    )
}

#[implement(IStream)]
struct BoundedStream {
    buffer: PageBuffer,
}

pub fn create() -> (IStream, PageBuffer) {
    let buffer = PageBuffer::default();
    (
        BoundedStream {
            buffer: buffer.clone(),
        }
        .into(),
        buffer,
    )
}

impl ISequentialStream_Impl for BoundedStream_Impl {
    fn Read(&self, pv: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
        if !read.is_null() {
            unsafe {
                *read = 0;
            }
        }
        if count == 0 {
            return HRESULT(0);
        }
        if pv.is_null() {
            return invalid().code();
        }
        let Ok(mut buffer) = self.buffer.lock() else {
            return invalid().code();
        };
        let target = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), count as usize) };
        match buffer.bytes.read(target) {
            Ok(actual) => {
                if !read.is_null() {
                    unsafe {
                        *read = actual as u32;
                    }
                }
                HRESULT(if actual < count as usize { 1 } else { 0 })
            }
            Err(_) => invalid().code(),
        }
    }
    fn Write(&self, pv: *const c_void, count: u32, written: *mut u32) -> HRESULT {
        if !written.is_null() {
            unsafe {
                *written = 0;
            }
        }
        if count == 0 {
            return HRESULT(0);
        }
        if pv.is_null() {
            return invalid().code();
        }
        let Ok(mut buffer) = self.buffer.lock() else {
            return invalid().code();
        };
        if u64::from(count) > MAXIMUM_BYTES.saturating_sub(buffer.bytes.position()) {
            return invalid().code();
        }
        let input = unsafe { std::slice::from_raw_parts(pv.cast::<u8>(), count as usize) };
        if buffer.bytes.write_all(input).is_err() {
            return invalid().code();
        }
        buffer.written = true;
        if !written.is_null() {
            unsafe {
                *written = count;
            }
        }
        HRESULT(0)
    }
}

impl IStream_Impl for BoundedStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, position: *mut u64) -> Result<()> {
        let mut buffer = self.buffer.lock().map_err(|_| invalid())?;
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => buffer.bytes.position(),
            STREAM_SEEK_END => buffer.bytes.get_ref().len() as u64,
            _ => return Err(invalid()),
        };
        let next = i128::from(base) + i128::from(offset);
        if next < 0 || next > i128::from(MAXIMUM_BYTES) {
            return Err(invalid());
        }
        buffer
            .bytes
            .seek(SeekFrom::Start(next as u64))
            .map_err(|_| invalid())?;
        if !position.is_null() {
            unsafe {
                *position = next as u64;
            }
        }
        Ok(())
    }
    fn SetSize(&self, size: u64) -> Result<()> {
        if size > MAXIMUM_BYTES {
            return Err(invalid());
        }
        self.buffer
            .lock()
            .map_err(|_| invalid())?
            .bytes
            .get_mut()
            .resize(size as usize, 0);
        Ok(())
    }
    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(Error::from_hresult(HRESULT(0x80004001u32 as i32)))
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(invalid())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(invalid())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(invalid())
    }
    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if stat.is_null() {
            return Err(invalid());
        }
        let buffer = self.buffer.lock().map_err(|_| invalid())?;
        unsafe {
            *stat = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: buffer.bytes.get_ref().len() as u64,
                ..Default::default()
            };
        }
        Ok(())
    }
    fn Clone(&self) -> Result<IStream> {
        Err(Error::from_hresult(HRESULT(0x80004001u32 as i32)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn driver_stream_rejects_oversized_writes_resizes_and_seeks() {
        let (stream, buffer) = create();
        unsafe {
            assert!(stream.SetSize(MAXIMUM_BYTES + 1).is_err());
            assert!(stream.Seek(-1, STREAM_SEEK_SET, None).is_err());
            assert!(
                stream
                    .Seek(MAXIMUM_BYTES as i64 + 1, STREAM_SEEK_SET, None)
                    .is_err()
            );
            stream
                .Seek(MAXIMUM_BYTES as i64, STREAM_SEEK_SET, None)
                .unwrap();
            assert!(stream.Write(b"x".as_ptr().cast(), 1, None).is_err());
            assert!(buffer.lock().unwrap().bytes.get_ref().is_empty());
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            stream.Write(b"abcd".as_ptr().cast(), 4, None).ok().unwrap();
            stream.Seek(-2, STREAM_SEEK_CUR, None).unwrap();
            stream.Write(b"XY".as_ptr().cast(), 2, None).ok().unwrap();
        }
        assert_eq!(buffer.lock().unwrap().bytes.get_ref(), b"abXY");
    }
}
