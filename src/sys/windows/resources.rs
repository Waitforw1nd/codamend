//! 只读取 Windows 可执行文件里的资源，不运行程序。
use std::{ffi::c_void, os::windows::ffi::OsStrExt, path::Path, ptr};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(lpLibFileName: *const u16, hFile: *mut c_void, dwFlags: u32) -> *mut c_void;
    fn FreeLibrary(hLibModule: *mut c_void) -> i32;
    fn FindResourceW(hModule: *mut c_void, lpName: *const u16, lpType: *const u16) -> *mut c_void;
    fn SizeofResource(hModule: *mut c_void, hResInfo: *mut c_void) -> u32;
    fn LoadResource(hModule: *mut c_void, hResInfo: *mut c_void) -> *mut c_void;
    fn LockResource(hResData: *mut c_void) -> *mut c_void;
}

/// 以纯数据文件方式映射 PE（绝不执行任何入口点或 `DllMain`），读取指定 `RT_RCDATA` 资源的 UTF-8 文本。
pub fn read_pe_rcdata_utf8(exe: &Path, resource_name: &str) -> Option<String> {
    const LOAD_LIBRARY_AS_DATAFILE: u32 = 0x0000_0002;
    const LOAD_LIBRARY_AS_IMAGE_RESOURCE: u32 = 0x0000_0020;
    const RT_RCDATA: *const u16 = 10usize as *const u16;

    let wide_path: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let wide_name: Vec<u16> = resource_name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hmod = LoadLibraryExW(
            wide_path.as_ptr(),
            ptr::null_mut(),
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        );
        if hmod.is_null() {
            return None;
        }
        let out = (|| {
            let hres = FindResourceW(hmod, wide_name.as_ptr(), RT_RCDATA);
            if hres.is_null() {
                return None;
            }
            let size = SizeofResource(hmod, hres) as usize;
            if size == 0 || size > (1 << 20) {
                return None;
            }
            let hdata = LoadResource(hmod, hres);
            if hdata.is_null() {
                return None;
            }
            let ptr = LockResource(hdata).cast::<u8>();
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
            String::from_utf8(bytes).ok()
        })();
        FreeLibrary(hmod);
        out
    }
}
