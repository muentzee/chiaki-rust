//! Minimal stand-in for `fxc.exe`, built on the d3dcompiler_47.dll that ships with Windows,
//! so gpui's shaders compile without the Windows SDK. Supports only gpui's arguments:
//! `/T target /E entry /Fh header /Vn name /O3 source`.
//!
//! rustc -O scripts/fxc-shim.rs -o target/fxc.exe, then set GPUI_FXC_PATH to that file.
use std::{collections::HashMap, ffi::{c_char, c_void, CString}, fmt::Write, fs, process::exit, ptr};

#[repr(C)]
struct Blob { vtbl: *const BlobVtbl }
#[repr(C)]
struct BlobVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: *const c_void,
    get_pointer: unsafe extern "system" fn(*mut Blob) -> *const u8,
    get_size: unsafe extern "system" fn(*mut Blob) -> usize,
}

#[link(name = "d3dcompiler_47", kind = "raw-dylib")]
extern "system" {
    fn D3DCompile(
        source: *const u8, size: usize, name: *const c_char, defines: *const c_void,
        include: *const c_void, entry: *const c_char, target: *const c_char,
        flags1: u32, flags2: u32, code: *mut *mut Blob, errors: *mut *mut Blob,
    ) -> i32;
}

const OPTIMIZATION_LEVEL3: u32 = 1 << 15;
/// D3D_COMPILE_STANDARD_FILE_INCLUDE
const STANDARD_INCLUDE: *const c_void = 1 as *const c_void;

fn bytes<'a>(blob: *mut Blob) -> &'a [u8] {
    if blob.is_null() {
        return &[];
    }
    // SAFETY: a non-null blob returned by D3DCompile, never released.
    unsafe {
        let vtbl = &*(*blob).vtbl;
        std::slice::from_raw_parts((vtbl.get_pointer)(blob), (vtbl.get_size)(blob))
    }
}

fn main() {
    let (mut options, mut source, mut args) = (HashMap::new(), None, std::env::args().skip(1));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "/T" | "/E" | "/Fh" | "/Vn" => { options.insert(arg, args.next().expect("missing value")); }
            "/O3" => {}
            _ if source.is_none() => source = Some(arg),
            _ => { eprintln!("unsupported argument {arg}"); exit(2) }
        }
    }
    let source = source.expect("missing source file");
    let text = fs::read(&source).expect("cannot read source");
    let c = |s: &str| CString::new(s).unwrap();
    let (name, entry, target) = (c(&source), c(&options["/E"]), c(&options["/T"]));
    let (mut code, mut errors) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: all pointers outlive the call.
    let hr = unsafe {
        D3DCompile(text.as_ptr(), text.len(), name.as_ptr(), ptr::null(), STANDARD_INCLUDE,
            entry.as_ptr(), target.as_ptr(), OPTIMIZATION_LEVEL3, 0, &mut code, &mut errors)
    };
    if hr < 0 {
        eprintln!("{}", String::from_utf8_lossy(bytes(errors)));
        exit(1);
    }
    let mut header = format!("const BYTE {}[] =\n{{", options["/Vn"]);
    for (i, byte) in bytes(code).iter().enumerate() {
        header.push_str(if i == 0 { "" } else { "," });
        header.push_str(if i % 16 == 0 { "\n" } else { " " });
        write!(header, "{byte:3}").unwrap();
    }
    header.push_str("\n};\n");
    fs::write(&options["/Fh"], header).expect("cannot write header");
}
