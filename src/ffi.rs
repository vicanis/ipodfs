use super::*;
use std::ffi::{c_char, c_void, CStr, CString, OsStr};
use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;

type Probe = extern "C" fn(*const c_char, *mut u32) -> u32;
type Progress = extern "C" fn(*mut c_void, usize, usize, *const c_char);

fn as_path(value: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(value.to_bytes()))
}

fn message(value: String) -> *mut c_char {
    CString::new(value.replace('\0', "�")).unwrap().into_raw()
}

#[no_mangle]
pub unsafe extern "C" fn ipod_prepare(
    root: *const c_char,
    storage: *const c_char,
    identity: *const c_char,
) -> *mut c_char {
    let root = as_path(CStr::from_ptr(root));
    let storage = as_path(CStr::from_ptr(storage));
    let identity = CStr::from_ptr(identity).to_string_lossy();
    match prepare_device(root, storage, &identity) {
        Ok(()) => std::ptr::null_mut(),
        Err(error) => message(error.to_string()),
    }
}

#[no_mangle]
pub unsafe extern "C" fn ipod_import(
    root: *const c_char,
    storage: *const c_char,
    identity: *const c_char,
    paths: *const *const c_char,
    count: usize,
    probe: Probe,
    progress: Progress,
    context: *mut c_void,
) -> *mut c_char {
    let root = as_path(CStr::from_ptr(root));
    let storage = as_path(CStr::from_ptr(storage));
    let identity = CStr::from_ptr(identity).to_string_lossy();
    let paths = std::slice::from_raw_parts(paths, count)
        .iter()
        .map(|path| as_path(CStr::from_ptr(*path)).to_path_buf())
        .collect::<Vec<_>>();

    let report = import(
        root,
        storage,
        &identity,
        &paths,
        |path| {
            let path =
                CString::new(path.as_os_str().as_bytes()).map_err(|_| "недопустимый путь")?;
            let mut duration_ms = 0;
            let format = match probe(path.as_ptr(), &mut duration_ms) {
                1 => Format::Mp3,
                2 => Format::M4a,
                4 => Format::Wav,
                5 => Format::Aiff,
                0 => return Err("формат не поддерживается".into()),
                _ => return Err("файл повреждён или не читается".into()),
            };
            Ok(Audio {
                format,
                duration_ms,
            })
        },
        |current, total, path| {
            let path = CString::new(path.file_name().unwrap_or_default().as_bytes()).unwrap();
            progress(context, current, total, path.as_ptr());
        },
    );
    let report = match report {
        Ok(report) => report,
        Err(error) => return message(format!("Импорт прерван. {error}")),
    };
    let mut summary = format!(
        "Добавлено: {}. Пропущено: {}.",
        report.added,
        report.skipped.len()
    );
    if let Some(error) = report.stopped {
        let _ = write!(summary, "\nИмпорт прерван. {error}");
    }
    for (file, reason) in report.skipped {
        let _ = write!(summary, "\n{}  —  {reason}", file.display());
    }
    message(summary)
}

#[no_mangle]
pub unsafe extern "C" fn ipod_free(pointer: *mut c_char) {
    if !pointer.is_null() {
        drop(CString::from_raw(pointer));
    }
}
