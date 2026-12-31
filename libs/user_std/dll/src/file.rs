use crate::io::{execute, status};
use crate::object::borrow;
use core::ffi::c_char;
use core::slice::from_raw_parts;
use core::str::from_utf8;
use user_api::Error;
use user_api::io::{BufferAccess, Operation, Registration};
use user_api::user_types::fs::{FILE_DIRECTORY, OpenFlagsMask, SEEK_CURRENT, SEEK_END, SEEK_START};
use user_std_abi::{BUFFER_TOO_SMALL, FileMetadata, INVALID_ARGUMENT, OK};

unsafe fn path_text<'a>(path: *const c_char, length: usize) -> Result<&'a str, Error> {
    if path.is_null() || length == 0 || length > isize::MAX as usize {
        return Err(Error::InvalidArgument);
    }
    from_utf8(unsafe { from_raw_parts(path.cast(), length) }).map_err(|_| Error::InvalidArgument)
}

unsafe fn output<T>(out: *mut T, call: impl FnOnce() -> Result<T, Error>) -> u64 {
    if out.is_null() || !out.is_aligned() {
        return INVALID_ARGUMENT;
    }
    match call() {
        Ok(value) => {
            unsafe { out.write(value) };
            OK
        }
        Err(error) => status(error),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_open(
    path: *const c_char,
    length: usize,
    flags: u32,
    opened: *mut u64,
) -> u64 {
    let mut size = 0;
    unsafe { file_open_with_size(path, length, flags, opened, &mut size) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_open_with_size(
    path: *const c_char,
    length: usize,
    flags: u32,
    opened: *mut u64,
    size: *mut u64,
) -> u64 {
    if size.is_null() || !size.is_aligned() || size == opened {
        return INVALID_ARGUMENT;
    }
    unsafe {
        output(opened, || {
            let path = path_text(path, length)?;
            let completion = execute(Operation::open(path, OpenFlagsMask::from_bits(flags))?)?;
            let length = completion.extra;
            let handle = completion.into_handle()?;
            size.write(length);
            Ok(handle.into_raw())
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_metadata(raw: u64, metadata: *mut FileMetadata) -> u64 {
    unsafe {
        output(metadata, || {
            let info = execute(Operation::metadata(borrow(&raw)?))?;
            Ok(FileMetadata {
                size: info.result,
                attributes: info.extra as u32,
                is_directory: u32::from(info.extra & FILE_DIRECTORY != 0),
            })
        })
    }
}

enum Transfer {
    Read(*mut u8),
    Write(*const u8),
    Append(*const u8),
}

unsafe fn transfer(
    raw: u64,
    position: *mut u64,
    action: Transfer,
    length: usize,
    transferred: *mut usize,
) -> u64 {
    if position.is_null()
        || !position.is_aligned()
        || position == transferred.cast()
        || length > isize::MAX as usize
    {
        return INVALID_ARGUMENT;
    }
    unsafe {
        output(transferred, || {
            let file = borrow(&raw)?;
            if length == 0 {
                return Ok(0);
            }
            let (ptr, access) = match action {
                Transfer::Read(ptr) => (ptr, BufferAccess::ReadWrite),
                Transfer::Write(ptr) | Transfer::Append(ptr) => {
                    (ptr.cast_mut(), BufferAccess::Read)
                }
            };
            let buffer = Registration::new(ptr, length, access)?;
            let offset = match action {
                Transfer::Append(_) => 0,
                _ => position.read(),
            };
            let operation = match action {
                Transfer::Read(_) => Operation::read(file, &buffer, 0..length, offset),
                Transfer::Write(_) => Operation::write(file, &buffer, 0..length, offset),
                Transfer::Append(_) => Operation::append(file, &buffer, 0..length),
            }?;
            let result = execute(operation);
            let (count, end) = match &result {
                Ok(completion) => (completion.result, completion.extra),
                Err(Error::Io {
                    status: BUFFER_TOO_SMALL,
                    result,
                    ..
                }) => {
                    transferred.write(*result as usize);
                    return Err(Error::BufferTooSmall(*result as usize));
                }
                Err(Error::Io { result, extra, .. }) => (*result, *extra),
                Err(error) => return Err(*error),
            };
            if count > length as u64 {
                return Err(Error::InvalidData);
            }
            if count != 0 {
                position.write(match action {
                    Transfer::Append(_) => end,
                    _ => offset + count,
                });
            }
            if result.is_err() {
                transferred.write(count as usize);
            }
            result.map(|_| count as usize)
        })
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_cursor_read(
    raw: u64,
    position: *mut u64,
    buffer: *mut u8,
    length: usize,
    transferred: *mut usize,
) -> u64 {
    unsafe { transfer(raw, position, Transfer::Read(buffer), length, transferred) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_read_at(
    raw: u64,
    buffer: *mut u8,
    length: usize,
    offset: u64,
    transferred: *mut usize,
) -> u64 {
    let mut position = offset;
    unsafe {
        transfer(
            raw,
            &mut position,
            Transfer::Read(buffer),
            length,
            transferred,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_cursor_write(
    raw: u64,
    position: *mut u64,
    buffer: *const u8,
    length: usize,
    transferred: *mut usize,
) -> u64 {
    unsafe { transfer(raw, position, Transfer::Write(buffer), length, transferred) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_write_at(
    raw: u64,
    buffer: *const u8,
    length: usize,
    offset: u64,
    transferred: *mut usize,
) -> u64 {
    let mut position = offset;
    unsafe {
        transfer(
            raw,
            &mut position,
            Transfer::Write(buffer),
            length,
            transferred,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_cursor_append(
    raw: u64,
    position: *mut u64,
    buffer: *const u8,
    length: usize,
    transferred: *mut usize,
) -> u64 {
    unsafe { transfer(raw, position, Transfer::Append(buffer), length, transferred) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_append(
    raw: u64,
    buffer: *const u8,
    length: usize,
    transferred: *mut usize,
) -> u64 {
    let mut position = 0;
    unsafe {
        transfer(
            raw,
            &mut position,
            Transfer::Append(buffer),
            length,
            transferred,
        )
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_cursor_seek(
    raw: u64,
    position: *mut u64,
    origin: u32,
    offset: i64,
) -> u64 {
    unsafe {
        output(position, || {
            let file = borrow(&raw)?;
            let base = match origin {
                SEEK_START => 0,
                SEEK_CURRENT => position.read(),
                SEEK_END => execute(Operation::metadata(file))?.result,
                _ => return Err(Error::InvalidArgument),
            };
            base.checked_add_signed(offset)
                .ok_or(Error::InvalidArgument)
        })
    }
}

fn submit(operation: Result<Operation<'_>, Error>) -> u64 {
    operation.and_then(execute).map_or_else(status, |_| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_flush(raw: u64) -> u64 {
    submit(borrow(&raw).map(Operation::flush))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_set_len(raw: u64, length: u64) -> u64 {
    submit(borrow(&raw).map(|file| Operation::set_len(file, length)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_delete(raw: u64) -> u64 {
    submit(borrow(&raw).map(Operation::delete))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_zero_range(raw: u64, offset: u64, length: u64) -> u64 {
    submit(borrow(&raw).and_then(|file| Operation::zero_range(file, offset, length)))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn file_rename(raw: u64, path: *const c_char, length: usize) -> u64 {
    submit(
        borrow(&raw).and_then(|file| Operation::rename(file, unsafe { path_text(path, length)? })),
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn delete_path(path: *const c_char, length: usize) -> u64 {
    submit(unsafe { path_text(path, length) }.and_then(Operation::delete_path))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn create_directory(path: *const c_char, length: usize) -> u64 {
    submit(unsafe { path_text(path, length) }.and_then(Operation::create_dir))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn remove_directory(path: *const c_char, length: usize) -> u64 {
    submit(unsafe { path_text(path, length) }.and_then(Operation::remove_dir))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn change_directory(path: *const c_char, length: usize) -> u64 {
    submit(unsafe { path_text(path, length) }.and_then(Operation::change_directory))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn list_directory(
    path: *const c_char,
    length: usize,
    buffer: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> u64 {
    if capacity > isize::MAX as usize {
        return INVALID_ARGUMENT;
    }
    unsafe {
        output(written, || {
            let path = path_text(path, length)?;
            let registration = if capacity == 0 {
                None
            } else {
                Some(Registration::new(
                    buffer,
                    capacity,
                    BufferAccess::ReadWrite,
                )?)
            };
            let range = registration.as_ref().map(|buffer| (buffer, 0..capacity));
            match execute(Operation::list_dir(path, range)?) {
                Ok(completion) if completion.result <= capacity as u64 => {
                    let bytes = if completion.result == 0 {
                        &[]
                    } else {
                        from_raw_parts(buffer, completion.result as usize)
                    };
                    if (!bytes.is_empty() && bytes.last() != Some(&0))
                        || bytes.iter().filter(|&&byte| byte == 0).count() as u64
                            != completion.extra
                    {
                        return Err(Error::InvalidData);
                    }
                    Ok(bytes.len())
                }
                Ok(_) => Err(Error::InvalidData),
                Err(Error::Io {
                    status: BUFFER_TOO_SMALL,
                    result,
                    ..
                }) => {
                    written.write(result as usize);
                    Err(Error::BufferTooSmall(result as usize))
                }
                Err(error) => Err(error),
            }
        })
    }
}
