use core::slice::from_raw_parts_mut;
use user_api::Error;
use user_api::memory::Reservation;
use user_api::process::image_path_into;
use user_std_abi::{
    APPLICATION_CACHE, APPLICATION_CONFIG, APPLICATION_DATA, APPLICATION_RESOURCES,
    APPLICATION_TEMP, BUFFER_TOO_SMALL, INVALID_ARGUMENT, INVALID_DATA, NO_MEMORY, OK, UNSUPPORTED,
};

#[unsafe(no_mangle)]
unsafe extern "C" fn known_directory(
    id: u32,
    out: *mut u8,
    capacity: u64,
    required: *mut u64,
) -> u64 {
    if required.is_null()
        || !required.is_aligned()
        || (capacity != 0 && out.is_null())
        || capacity > isize::MAX as u64
    {
        return INVALID_ARGUMENT;
    }
    unsafe { required.write(0) };
    let suffix = match id {
        APPLICATION_RESOURCES => "/resources",
        APPLICATION_CONFIG => "/sandbox/config",
        APPLICATION_DATA => "/sandbox/data",
        APPLICATION_CACHE => "/sandbox/cache",
        APPLICATION_TEMP => "/sandbox/temp",
        _ => return UNSUPPORTED,
    };

    let mut local = [0; 512];
    let reservation;
    let image = match image_path_into(&mut local) {
        Ok(path) => path,
        Err(Error::BufferTooSmall(size)) if size <= isize::MAX as usize => {
            let Ok(memory) = Reservation::reserve(size, size) else {
                return NO_MEMORY;
            };
            reservation = memory;
            let buffer = unsafe {
                reservation.as_ptr().write_bytes(0, size);
                from_raw_parts_mut(reservation.as_ptr(), size)
            };
            let Ok(path) = image_path_into(buffer) else {
                return INVALID_DATA;
            };
            path
        }
        Err(_) => return INVALID_DATA,
    };

    let Some((directory, executable)) = image.rsplit_once(['/', '\\']) else {
        return UNSUPPORTED;
    };
    let Some((root, bin)) = directory.rsplit_once(['/', '\\']) else {
        return UNSUPPORTED;
    };
    let Some((name, extension)) = root.rsplit_once('.') else {
        return UNSUPPORTED;
    };
    if executable.is_empty()
        || !bin.eq_ignore_ascii_case("bin")
        || name.is_empty()
        || name.ends_with(['/', '\\'])
        || !extension.eq_ignore_ascii_case("app")
    {
        return UNSUPPORTED;
    }

    let length = (root.len() + suffix.len()) as u64;
    unsafe { required.write(length) };
    if capacity < length {
        return BUFFER_TOO_SMALL;
    }
    unsafe {
        out.copy_from_nonoverlapping(root.as_ptr(), root.len());
        out.add(root.len())
            .copy_from_nonoverlapping(suffix.as_ptr(), suffix.len());
    }
    OK
}
