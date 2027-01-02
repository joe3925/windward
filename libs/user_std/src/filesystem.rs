use crate::abi::FileMetadata;
use crate::imports;
use crate::{Error, abi};
#[cfg(feature = "alloc")]
use alloc::{string::String, vec::Vec};
#[cfg(feature = "alloc")]
use core::ops::Deref;
use core::str::{SplitTerminator, from_utf8};
use user_api::Handle;
#[cfg(feature = "alloc")]
pub use user_acl::{AccessEntry, AccessTarget, FileRights, Inheritance, SecurityDescriptor};
#[cfg(feature = "alloc")]
pub use user_acl::api::{effective_access, security, set_owner, set_security};
pub use user_api::user_types::fs::{OpenFlags, OpenFlagsMask};
use user_api::user_types::fs::{SEEK_CURRENT, SEEK_END};
use user_api::user_types::status::is_err;

#[derive(Debug)]
pub struct File {
    handle: Handle,
    cursor: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Metadata {
    pub size: u64,
    pub attributes: u32,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

impl File {
    pub fn open(path: &str) -> Result<Self, Error> {
        Self::open_with_flags(path, OpenFlags::ReadOnly | OpenFlags::Open)
    }

    pub fn open_with_flags(path: &str, flags: impl Into<OpenFlagsMask>) -> Result<Self, Error> {
        let mut handle = 0;
        let status = unsafe {
            imports::file_open(
                path.as_ptr().cast(),
                path.len(),
                flags.into().0,
                &raw mut handle,
            )
        };
        Self::opened(status, handle)
    }

    pub fn open_with_size(
        path: &str,
        flags: impl Into<OpenFlagsMask>,
    ) -> Result<(Self, u64), Error> {
        let mut handle = 0;
        let mut size = 0;
        let status = unsafe {
            imports::file_open_with_size(
                path.as_ptr().cast(),
                path.len(),
                flags.into().0,
                &raw mut handle,
                &raw mut size,
            )
        };
        Ok((Self::opened(status, handle)?, size))
    }

    fn opened(status: u64, raw: u64) -> Result<Self, Error> {
        Error::check(status, 0)?;
        if raw == 0 || is_err(raw) {
            return Err(Error::InvalidData);
        }
        Ok(Self::from_handle(unsafe { Handle::from_raw(raw) }))
    }

    pub fn from_handle(handle: Handle) -> Self {
        Self { handle, cursor: 0 }
    }

    pub const fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn into_handle(self) -> Handle {
        self.handle
    }

    pub fn metadata(&self) -> Result<Metadata, Error> {
        let mut data = FileMetadata::default();
        let status = unsafe { imports::file_metadata(self.handle.as_raw(), &raw mut data) };
        Error::check(status, 0)?;
        Ok(Metadata {
            size: data.size,
            attributes: data.attributes,
            is_dir: data.is_directory != 0,
        })
    }

    pub const fn position(&self) -> u64 {
        self.cursor
    }

    pub fn seek(&mut self, from: SeekFrom) -> Result<u64, Error> {
        let (origin, offset) = match from {
            SeekFrom::Start(offset) => {
                self.cursor = offset;
                return Ok(offset);
            }
            SeekFrom::Current(offset) => (SEEK_CURRENT, offset),
            SeekFrom::End(offset) => (SEEK_END, offset),
        };
        let status = unsafe {
            imports::file_cursor_seek(self.handle.as_raw(), &raw mut self.cursor, origin, offset)
        };
        Error::check(status, 0)?;
        Ok(self.cursor)
    }

    pub fn read(&mut self, output: &mut [u8]) -> Result<usize, Error> {
        transfer(output.len(), |count| unsafe {
            imports::file_cursor_read(
                self.handle.as_raw(),
                &raw mut self.cursor,
                output.as_mut_ptr(),
                output.len(),
                count,
            )
        })
    }

    pub fn read_at(&self, output: &mut [u8], offset: u64) -> Result<usize, Error> {
        transfer(output.len(), |count| unsafe {
            imports::file_read_at(
                self.handle.as_raw(),
                output.as_mut_ptr(),
                output.len(),
                offset,
                count,
            )
        })
    }

    pub fn write(&mut self, input: &[u8]) -> Result<usize, Error> {
        transfer(input.len(), |count| unsafe {
            imports::file_cursor_write(
                self.handle.as_raw(),
                &raw mut self.cursor,
                input.as_ptr(),
                input.len(),
                count,
            )
        })
    }

    pub fn write_at(&self, input: &[u8], offset: u64) -> Result<usize, Error> {
        transfer(input.len(), |count| unsafe {
            imports::file_write_at(
                self.handle.as_raw(),
                input.as_ptr(),
                input.len(),
                offset,
                count,
            )
        })
    }

    pub fn append(&mut self, input: &[u8]) -> Result<usize, Error> {
        transfer(input.len(), |count| unsafe {
            imports::file_cursor_append(
                self.handle.as_raw(),
                &raw mut self.cursor,
                input.as_ptr(),
                input.len(),
                count,
            )
        })
    }

    pub fn flush(&self) -> Result<(), Error> {
        Error::check(unsafe { imports::file_flush(self.handle.as_raw()) }, 0)
    }

    pub fn set_len(&self, length: u64) -> Result<(), Error> {
        Error::check(
            unsafe { imports::file_set_len(self.handle.as_raw(), length) },
            0,
        )
    }

    pub fn delete(&self) -> Result<(), Error> {
        Error::check(unsafe { imports::file_delete(self.handle.as_raw()) }, 0)
    }

    pub fn zero_range(&self, offset: u64, length: u64) -> Result<(), Error> {
        let status = unsafe { imports::file_zero_range(self.handle.as_raw(), offset, length) };
        Error::check(status, 0)
    }

    pub fn rename(&self, path: &str) -> Result<(), Error> {
        let status =
            unsafe { imports::file_rename(self.handle.as_raw(), path.as_ptr().cast(), path.len()) };
        Error::check(status, 0)
    }
}

fn transfer(length: usize, call: impl FnOnce(*mut usize) -> u64) -> Result<usize, Error> {
    if length == 0 {
        return Ok(0);
    }
    let mut transferred = 0;
    let status = call(&raw mut transferred);
    if status == abi::BUFFER_TOO_SMALL {
        return Err(Error::BufferTooSmall(transferred));
    }
    if transferred > length {
        return Err(Error::InvalidData);
    }
    if status != abi::OK && transferred != 0 {
        return Err(Error::Io {
            status,
            transferred,
        });
    }
    Error::check(status, 0)?;
    Ok(transferred)
}

pub fn delete_path(path: &str) -> Result<(), Error> {
    let status = unsafe { imports::delete_path(path.as_ptr().cast(), path.len()) };
    Error::check(status, 0)
}

pub fn create_dir(path: &str) -> Result<(), Error> {
    let status = unsafe { imports::create_directory(path.as_ptr().cast(), path.len()) };
    Error::check(status, 0)
}

pub fn remove_dir(path: &str) -> Result<(), Error> {
    let status = unsafe { imports::remove_directory(path.as_ptr().cast(), path.len()) };
    Error::check(status, 0)
}

pub fn change_directory(path: &str) -> Result<(), Error> {
    let status = unsafe { imports::change_directory(path.as_ptr().cast(), path.len()) };
    Error::check(status, 0)
}

pub fn list_dir<'a>(path: &str, output: &'a mut [u8]) -> Result<SplitTerminator<'a, char>, Error> {
    let mut written = 0;
    let status = unsafe {
        imports::list_directory(
            path.as_ptr().cast(),
            path.len(),
            output.as_mut_ptr(),
            output.len(),
            &raw mut written,
        )
    };
    Error::check(status, written)?;
    let bytes = output.get(..written).ok_or(Error::InvalidData)?;
    let names = from_utf8(bytes).map_err(|_| Error::InvalidData)?;
    if !names.is_empty() && !names.ends_with('\0') {
        return Err(Error::InvalidData);
    }
    Ok(names.split_terminator('\0'))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum KnownDirectory {
    ApplicationResources = abi::APPLICATION_RESOURCES,
    ApplicationConfig = abi::APPLICATION_CONFIG,
    ApplicationData = abi::APPLICATION_DATA,
    ApplicationCache = abi::APPLICATION_CACHE,
    ApplicationTemp = abi::APPLICATION_TEMP,
}

impl KnownDirectory {
    fn read(self, buffer: &mut [u8]) -> Result<usize, Error> {
        let mut length = 0;
        let status = unsafe {
            imports::known_directory(
                self as u32,
                buffer.as_mut_ptr(),
                buffer.len() as u64,
                &raw mut length,
            )
        };
        let length = usize::try_from(length).map_err(|_| Error::InvalidData)?;
        Error::check(status, length)?;
        if length == 0 || length > buffer.len() {
            return Err(Error::InvalidData);
        }
        Ok(length)
    }

    pub fn resolve_into(self, buffer: &mut [u8]) -> Result<&str, Error> {
        let length = self.read(buffer)?;
        from_utf8(&buffer[..length]).map_err(|_| Error::InvalidData)
    }

    #[cfg(feature = "alloc")]
    pub fn resolve(self) -> Result<DirectoryPath, Error> {
        let mut bytes = Vec::new();
        loop {
            match self.read(&mut bytes) {
                Err(Error::BufferTooSmall(size)) if size > bytes.len() => {
                    bytes
                        .try_reserve_exact(size - bytes.len())
                        .map_err(|_| Error::NoMemory)?;
                    bytes.resize(size, 0);
                }
                Err(error) => return Err(error),
                Ok(length) => {
                    bytes.truncate(length);
                    let path = String::from_utf8(bytes).map_err(|_| Error::InvalidData)?;
                    return Ok(DirectoryPath(path));
                }
            }
        }
    }
}

#[cfg(feature = "alloc")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryPath(String);

#[cfg(feature = "alloc")]
impl DirectoryPath {
    pub fn join(&self, relative: &str) -> String {
        let mut path = String::with_capacity(self.len() + 1 + relative.len());
        path.push_str(self);
        if !relative.is_empty() {
            if !self.ends_with(['/', '\\']) {
                path.push('/');
            }
            path.push_str(relative.trim_start_matches(['/', '\\']));
        }
        path
    }
}

#[cfg(feature = "alloc")]
impl Deref for DirectoryPath {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}
