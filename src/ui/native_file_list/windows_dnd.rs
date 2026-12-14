use super::windows::{HostInner, resolve_shell_menu_pidls};
use super::{
    NativePaneEvent, RemoteDragContext, can_accept_pane_drop, format_drop_target_label,
    is_unwritable_pane_root, map_row_index_to_entry, resolve_drop_destination_dir,
    sanitize_external_drag_component,
};
use crate::i18n::i18n;
use crate::models::FileEntry;
use crate::services::runtime::tokio_runtime;
use crate::services::transfer_manager::{TrackedDownloadReader, TrackedStreamError};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use windows::Win32::Foundation::{
    COLORREF, DATA_S_SAMEFORMATETC, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED,
    E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, ERROR_CANCELLED, FILETIME,
    GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, OLE_E_ADVISENOTSUPPORTED, POINT, POINTL, RECT,
    S_FALSE, S_OK, SIZE, STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, GdiFlush, GetDC, HBITMAP, HGDIOBJ, ReleaseDC, ScreenToClient,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT,
    FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl, IDataObject_Vtbl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, IStream_Vtbl,
    LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STREAM_SEEK,
    STREAM_SEEK_CUR, STREAM_SEEK_SET, STGTY_STREAM, TYMED_GDI, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{
    GLOBAL_ALLOC_FLAGS, GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize,
    GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_BITMAP, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
    IDropTarget_Impl, IDropTarget_Vtbl, OleDuplicateData, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Controls::{
    HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw, LIST_VIEW_ITEM_STATE_FLAGS, LVHITTESTINFO,
    LVIS_DROPHILITED, LVITEMW, LVM_HITTEST, LVM_SETITEMSTATE,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CFSTR_DROPDESCRIPTION, CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CLSID_DragDropHelper,
    DROPDESCRIPTION, DROPIMAGE_COPY, DROPIMAGE_INVALID, DROPIMAGETYPE,
    DSH_ALLOWDROPDESCRIPTIONTEXT, DragQueryFileW, FD_ATTRIBUTES, FD_FILESIZE, FD_UNICODE,
    FD_WRITESTIME, FILEDESCRIPTORW, HDROP, IDataObjectAsyncCapability,
    IDataObjectAsyncCapability_Impl, IDataObjectAsyncCapability_Vtbl, IDragSourceHelper,
    IDropTargetHelper, ILClone, ILRemoveLastID, IPersistFolder2, SHCreateDataObject,
    SHCreateStdEnumFmtEtc, SHDRAGIMAGE, SHParseDisplayName,
};
use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
use windows::core::{BOOL, HRESULT, Interface, PCWSTR, PWSTR, Ref, w};

// Generates the same `#[repr(C)]` ComObject outer wrapper as `#[windows::core::implement(...)]`
// without requiring `windows-core` as a direct dependency in `Cargo.toml`.
macro_rules! implement_com_object {
    ($vis:vis $struct_ident:ident => $impl_ident:ident {
        $f0:ident : $iface0:ty => $vtbl0:ident
    }) => {
        implement_com_object!(@inner $vis $struct_ident => $impl_ident, [
            ($f0, $iface0, $vtbl0, VTABLE_0, -1isize)
        ]);
    };
    ($vis:vis $struct_ident:ident => $impl_ident:ident {
        $f0:ident : $iface0:ty => $vtbl0:ident,
        $f1:ident : $iface1:ty => $vtbl1:ident
    }) => {
        implement_com_object!(@inner $vis $struct_ident => $impl_ident, [
            ($f0, $iface0, $vtbl0, VTABLE_0, -1isize),
            ($f1, $iface1, $vtbl1, VTABLE_1, -2isize)
        ]);
    };
    (@inner $vis:vis $struct_ident:ident => $impl_ident:ident, [
        $(($field:ident, $iface:ty, $vtbl:ident, $vconst:ident, $offset:expr)),+
    ]) => {
        #[repr(C)]
        #[allow(non_camel_case_types)]
        $vis struct $impl_ident {
            identity: &'static windows::core::IInspectable_Vtbl,
            $( $field: &'static $vtbl, )+
            this: $struct_ident,
            count: windows::core::imp::WeakRefCount,
        }

        impl ::core::ops::Deref for $impl_ident {
            type Target = $struct_ident;
            #[inline(always)]
            fn deref(&self) -> &Self::Target {
                &self.this
            }
        }

        impl $impl_ident {
            const VTABLE_IDENTITY: windows::core::IInspectable_Vtbl =
                windows::core::IInspectable_Vtbl::new::<
                    $impl_ident,
                    windows::core::IInspectable,
                    0,
                >();
            $(
                const $vconst: $vtbl = $vtbl::new::<$impl_ident, $offset>();
            )+
        }

        impl windows::core::IUnknownImpl for $impl_ident {
            type Impl = $struct_ident;

            #[inline(always)]
            fn get_impl(&self) -> &Self::Impl {
                &self.this
            }

            #[inline(always)]
            fn get_impl_mut(&mut self) -> &mut Self::Impl {
                &mut self.this
            }

            #[inline(always)]
            fn into_inner(self) -> Self::Impl {
                self.this
            }

            #[inline(always)]
            fn AddRef(&self) -> u32 {
                self.count.add_ref()
            }

            #[inline(always)]
            unsafe fn Release(self_: *mut Self) -> u32 {
                let remaining = unsafe { (*self_).count.release() };
                if remaining == 0 {
                    _ = unsafe { windows::core::imp::Box::from_raw(self_) };
                }
                remaining
            }

            #[inline(always)]
            fn is_reference_count_one(&self) -> bool {
                self.count.is_one()
            }

            unsafe fn GetTrustLevel(&self, value: *mut i32) -> windows::core::HRESULT {
                if value.is_null() {
                    return windows::core::imp::E_POINTER;
                }
                unsafe {
                    *value = 0;
                }
                windows::core::HRESULT(0)
            }

            fn to_object(&self) -> windows::core::ComObject<Self::Impl> {
                self.count.add_ref();
                unsafe {
                    windows::core::ComObject::from_raw(
                        ::core::ptr::NonNull::new_unchecked(self as *const Self as *mut Self),
                    )
                }
            }

            unsafe fn QueryInterface(
                &self,
                iid: *const windows::core::GUID,
                interface: *mut *mut ::core::ffi::c_void,
            ) -> windows::core::HRESULT {
                unsafe {
                    if iid.is_null() || interface.is_null() {
                        return windows::core::imp::E_POINTER;
                    }
                    let iid = *iid;
                    let interface_ptr: *const ::core::ffi::c_void = 'found: {
                        if iid == <windows::core::IUnknown as windows::core::Interface>::IID
                            || iid == <windows::core::IInspectable as windows::core::Interface>::IID
                            || iid == <windows::core::imp::IAgileObject as windows::core::Interface>::IID
                        {
                            break 'found &self.identity as *const _ as *const ::core::ffi::c_void;
                        }
                        $(
                            if $vtbl::matches(&iid) {
                                break 'found &self.$field as *const _ as *const ::core::ffi::c_void;
                            }
                        )+
                        if iid == <windows::core::imp::IMarshal as windows::core::Interface>::IID {
                            return windows::core::imp::marshaler(
                                <Self as windows::core::IUnknownImpl>::to_interface(self),
                                interface,
                            );
                        }
                        let tear_off_ptr =
                            self.count.query(&iid, &self.identity as *const _ as *mut _);
                        if !tear_off_ptr.is_null() {
                            *interface = tear_off_ptr;
                            return windows::core::HRESULT(0);
                        }
                        *interface = ::core::ptr::null_mut();
                        return windows::core::imp::E_NOINTERFACE;
                    };
                    *interface = interface_ptr as *mut ::core::ffi::c_void;
                    self.count.add_ref();
                    windows::core::HRESULT(0)
                }
            }
        }

        impl windows::core::ComObjectInner for $struct_ident {
            type Outer = $impl_ident;

            fn into_object(self) -> windows::core::ComObject<Self> {
                let outer = $impl_ident {
                    identity: &$impl_ident::VTABLE_IDENTITY,
                    $( $field: &$impl_ident::$vconst, )+
                    count: windows::core::imp::WeakRefCount::new(),
                    this: self,
                };
                let boxed = windows::core::imp::Box::new(outer);
                unsafe {
                    let ptr = windows::core::imp::Box::into_raw(boxed);
                    windows::core::ComObject::from_raw(::core::ptr::NonNull::new_unchecked(ptr))
                }
            }
        }

        impl windows::core::ComObjectInterface<windows::core::IUnknown> for $impl_ident {
            #[inline(always)]
            fn as_interface_ref(&self) -> windows::core::InterfaceRef<'_, windows::core::IUnknown> {
                unsafe { ::core::mem::transmute(&self.identity) }
            }
        }

        impl windows::core::ComObjectInterface<windows::core::IInspectable> for $impl_ident {
            #[inline(always)]
            fn as_interface_ref(&self) -> windows::core::InterfaceRef<'_, windows::core::IInspectable> {
                unsafe { ::core::mem::transmute(&self.identity) }
            }
        }

        impl From<$struct_ident> for windows::core::IUnknown {
            #[inline(always)]
            fn from(this: $struct_ident) -> Self {
                windows::core::ComObject::new(this).into_interface()
            }
        }

        $(
            impl windows::core::ComObjectInterface<$iface> for $impl_ident {
                #[inline(always)]
                fn as_interface_ref(&self) -> windows::core::InterfaceRef<'_, $iface> {
                    unsafe { ::core::mem::transmute(&self.$field) }
                }
            }

            impl From<$struct_ident> for $iface {
                #[inline(always)]
                fn from(this: $struct_ident) -> Self {
                    windows::core::ComObject::new(this).into_interface()
                }
            }
        )+
    };
}

#[cfg(test)]
pub(super) use implement_com_object;

const MAX_DESCRIPTOR_UTF16_LEN: usize = 259;
const UNIX_TO_WINDOWS_EPOCH_SECS: i64 = 11_644_473_600;
const WINDOWS_TICKS_PER_SEC: i64 = 10_000_000;

fn register_clipboard_format_cached(slot: &'static OnceLock<u16>, name: PCWSTR) -> u16 {
    *slot.get_or_init(|| {
        let raw = unsafe { RegisterClipboardFormatW(name) };
        debug_assert!(raw != 0 && raw <= u16::MAX as u32);
        raw as u16
    })
}

pub fn cf_rustduck_source_pane() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, w!("Rustduck.SourcePane"))
}

pub fn cf_rustduck_remote_paths() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, w!("Rustduck.RemotePaths"))
}

pub fn cf_file_group_descriptor_w() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, CFSTR_FILEDESCRIPTORW)
}

pub fn cf_file_contents() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, CFSTR_FILECONTENTS)
}

pub fn cf_drop_description() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, CFSTR_DROPDESCRIPTION)
}

pub fn cf_drag_source_helper_flags() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, w!("DragSourceHelperFlags"))
}

pub fn cf_disable_drag_text() -> u16 {
    static CF: OnceLock<u16> = OnceLock::new();
    register_clipboard_format_cached(&CF, w!("DisableDragText"))
}

unsafe fn read_hglobal_bytes(data_obj: &IDataObject, cf_format: u16) -> Option<Vec<u8>> {
    let fmt = FORMATETC {
        cfFormat: cf_format,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let mut medium = unsafe { data_obj.GetData(&fmt).ok()? };
    if medium.tymed != TYMED_HGLOBAL.0 as u32 {
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        return None;
    }

    let hglobal = unsafe { medium.u.hGlobal };
    let out = if hglobal.is_invalid() {
        None
    } else {
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 {
            Some(Vec::new())
        } else {
            let ptr = unsafe { GlobalLock(hglobal) } as *const u8;
            if ptr.is_null() {
                None
            } else {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
                unsafe {
                    let _ = GlobalUnlock(hglobal);
                }
                Some(bytes)
            }
        }
    };

    unsafe {
        ReleaseStgMedium(&mut medium);
    }
    out
}

unsafe fn alloc_hglobal_bytes(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    let alloc_len = bytes.len().max(1);
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_len)? };
    if !bytes.is_empty() {
        let ptr = unsafe { GlobalLock(hglobal) } as *mut u8;
        if ptr.is_null() {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = GlobalUnlock(hglobal);
        }
    }
    Ok(hglobal)
}

unsafe fn set_hglobal_bytes(
    data_obj: &IDataObject,
    cf_format: u16,
    bytes: &[u8],
) -> windows::core::Result<()> {
    let hglobal = unsafe { alloc_hglobal_bytes(bytes)? };
    let fmt = FORMATETC {
        cfFormat: cf_format,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let mut medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: hglobal },
        pUnkForRelease: ManuallyDrop::new(None),
    };
    let res = unsafe { data_obj.SetData(&fmt, &medium, true) };
    if res.is_err() {
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
    }
    res
}

pub fn read_source_pane_marker(data_obj: &IDataObject) -> Option<bool> {
    let bytes = unsafe { read_hglobal_bytes(data_obj, cf_rustduck_source_pane())? };
    match bytes.first().copied() {
        Some(1) => Some(true),
        Some(2) => Some(false),
        _ => None,
    }
}

pub fn read_remote_paths_from_data_object(data_obj: &IDataObject) -> Vec<String> {
    let Some(bytes) = (unsafe { read_hglobal_bytes(data_obj, cf_rustduck_remote_paths()) }) else {
        return Vec::new();
    };
    let payload = bytes.split(|&b| b == 0).next().unwrap_or(&[]);
    let Ok(text) = std::str::from_utf8(payload) else {
        return Vec::new();
    };
    text.split('\n')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn read_hdrop_paths_from_data_object(data_obj: &IDataObject) -> Vec<String> {
    let fmt = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let Ok(mut medium) = (unsafe { data_obj.GetData(&fmt) }) else {
        return Vec::new();
    };
    if medium.tymed != TYMED_HGLOBAL.0 as u32 {
        unsafe {
            ReleaseStgMedium(&mut medium);
        }
        return Vec::new();
    }

    let hglobal = unsafe { medium.u.hGlobal };
    let mut paths = Vec::new();
    if !hglobal.is_invalid() {
        let hdrop = HDROP(hglobal.0);
        let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) };
        for idx in 0..count {
            let len = unsafe { DragQueryFileW(hdrop, idx, None) } as usize;
            if len > 0 {
                let mut buf = vec![0u16; len + 1];
                let written = unsafe { DragQueryFileW(hdrop, idx, Some(&mut buf)) } as usize;
                let path = String::from_utf16_lossy(&buf[..written]);
                if !path.is_empty() {
                    paths.push(path);
                }
            }
        }
    }

    unsafe {
        ReleaseStgMedium(&mut medium);
    }
    paths
}

/// Builds an unmarked Shell `IDataObject` via `SHCreateDataObject` (matching an external Explorer drag).
///
/// # Safety
/// Must be called on an OLE-initialized (`OleInitialize`) thread.
pub(super) unsafe fn build_raw_shell_data_object(
    parent_dir: &str,
    selected_paths: &[String],
) -> anyhow::Result<IDataObject> {
    let (folder, child_pidls, mut pidl_guard) =
        unsafe { resolve_shell_menu_pidls(parent_dir, selected_paths)? };

    let mut parent_pidl: *const ITEMIDLIST = null();
    if let Ok(pf2) = folder.cast::<IPersistFolder2>()
        && let Ok(cur) = unsafe { pf2.GetCurFolder() }
        && !cur.is_null()
    {
        pidl_guard.push(cur);
        parent_pidl = cur as *const ITEMIDLIST;
    }

    if parent_pidl.is_null() && !parent_dir.trim().is_empty() && parent_dir.trim() != "/" {
        let wparent: Vec<u16> = parent_dir
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut parsed_parent: *mut ITEMIDLIST = null_mut();
        if unsafe {
            SHParseDisplayName(PCWSTR(wparent.as_ptr()), None, &mut parsed_parent, 0, None)
        }
        .is_ok()
            && !parsed_parent.is_null()
        {
            pidl_guard.push(parsed_parent);
            parent_pidl = parsed_parent as *const ITEMIDLIST;
        }
    }

    if parent_pidl.is_null()
        && let Some(&first_full) = pidl_guard.0.first()
        && !first_full.is_null()
    {
        let cloned = unsafe { ILClone(first_full as *const ITEMIDLIST) };
        if !cloned.is_null() {
            unsafe {
                let _ = ILRemoveLastID(Some(cloned));
            }
            pidl_guard.push(cloned);
            parent_pidl = cloned as *const ITEMIDLIST;
        }
    }

    if parent_pidl.is_null() {
        anyhow::bail!("failed to resolve parent PIDL for {parent_dir}");
    }

    Ok(unsafe { SHCreateDataObject(Some(parent_pidl), Some(&child_pidls), None)? })
}

/// Builds an OLE Shell `IDataObject` via `SHCreateDataObject` for local paths and marks it
/// with `cf_rustduck_source_pane() = 1u8`.
///
/// # Safety
/// Must be called on an OLE-initialized (`OleInitialize`) thread.
pub unsafe fn build_local_shell_data_object(
    parent_dir: &str,
    selected_paths: &[String],
) -> anyhow::Result<IDataObject> {
    let data_obj = unsafe { build_raw_shell_data_object(parent_dir, selected_paths)? };
    unsafe {
        set_hglobal_bytes(&data_obj, cf_rustduck_source_pane(), &[1u8])?;
    }
    Ok(data_obj)
}

#[derive(Clone)]
struct ResolvedVirtualEntry {
    relative_path: String,
    file_name: String,
    remote_path: String,
    is_dir: bool,
    size: u64,
    modified_unix: Option<i64>,
}

struct StoredMedium {
    medium: STGMEDIUM,
}

unsafe impl Send for StoredMedium {}
unsafe impl Sync for StoredMedium {}

impl Drop for StoredMedium {
    fn drop(&mut self) {
        unsafe {
            ReleaseStgMedium(&mut self.medium);
        }
    }
}

unsafe fn clone_hglobal(src: HGLOBAL) -> windows::core::Result<HGLOBAL> {
    if src.is_invalid() {
        return Err(E_INVALIDARG.into());
    }
    let size = unsafe { GlobalSize(src) };
    let dst = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size)? };
    if size > 0 {
        let src_ptr = unsafe { GlobalLock(src) } as *const u8;
        if src_ptr.is_null() {
            unsafe {
                let _ = GlobalFree(Some(dst));
            }
            return Err(E_FAIL.into());
        }
        let dst_ptr = unsafe { GlobalLock(dst) } as *mut u8;
        if dst_ptr.is_null() {
            unsafe {
                let _ = GlobalUnlock(src);
                let _ = GlobalFree(Some(dst));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, size);
            let _ = GlobalUnlock(dst);
            let _ = GlobalUnlock(src);
        }
    }
    Ok(dst)
}

unsafe fn clone_stgmedium(src: &STGMEDIUM) -> windows::core::Result<STGMEDIUM> {
    if src.tymed == TYMED_HGLOBAL.0 as u32 {
        let hglobal = unsafe { clone_hglobal(src.u.hGlobal)? };
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    } else if src.tymed == TYMED_GDI.0 as u32 {
        let dup = unsafe {
            OleDuplicateData(
                HANDLE(src.u.hBitmap.0),
                CF_BITMAP,
                GLOBAL_ALLOC_FLAGS(0),
            )
        };
        if dup.is_invalid() {
            return Err(E_FAIL.into());
        }
        Ok(STGMEDIUM {
            tymed: TYMED_GDI.0 as u32,
            u: STGMEDIUM_0 {
                hBitmap: HBITMAP(dup.0),
            },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    } else if src.tymed == TYMED_ISTREAM.0 as u32 {
        let stream = unsafe { (*src.u.pstm).clone() }.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    } else {
        Err(DV_E_TYMED.into())
    }
}

fn unix_secs_to_filetime(secs: i64) -> Option<FILETIME> {
    let win_secs = secs.checked_add(UNIX_TO_WINDOWS_EPOCH_SECS)?;
    let ticks = win_secs.checked_mul(WINDOWS_TICKS_PER_SEC)?;
    if ticks <= 0 {
        return None;
    }
    let u = ticks as u64;
    Some(FILETIME {
        dwLowDateTime: u as u32,
        dwHighDateTime: (u >> 32) as u32,
    })
}

fn validate_rel_path_len(rel_path: &str) -> windows::core::Result<()> {
    if rel_path.encode_utf16().count() > MAX_DESCRIPTOR_UTF16_LEN {
        Err(E_FAIL.into())
    } else {
        Ok(())
    }
}

fn build_stage1_entries(selected: &[FileEntry]) -> windows::core::Result<Vec<ResolvedVirtualEntry>> {
    let mut out = Vec::with_capacity(selected.len());
    for entry in selected {
        let Some(safe_name) = sanitize_external_drag_component(&entry.name) else {
            continue;
        };
        validate_rel_path_len(&safe_name)?;
        let is_dir = entry.kind.is_dir_like();
        out.push(ResolvedVirtualEntry {
            relative_path: safe_name.clone(),
            file_name: safe_name,
            remote_path: entry.path.clone(),
            is_dir,
            size: if is_dir { 0 } else { entry.size },
            modified_unix: entry.modified_unix,
        });
    }
    Ok(out)
}

async fn expand_remote_entries_async(
    selected: Vec<FileEntry>,
    drag_ctx: Option<RemoteDragContext>,
) -> windows::core::Result<Vec<ResolvedVirtualEntry>> {
    let mut out = Vec::new();
    let mut visited_dirs = HashSet::new();

    for entry in selected {
        let Some(safe_name) = sanitize_external_drag_component(&entry.name) else {
            continue;
        };
        validate_rel_path_len(&safe_name)?;
        let is_dir = entry.kind.is_dir_like();
        out.push(ResolvedVirtualEntry {
            relative_path: safe_name.clone(),
            file_name: safe_name.clone(),
            remote_path: entry.path.clone(),
            is_dir,
            size: if is_dir { 0 } else { entry.size },
            modified_unix: entry.modified_unix,
        });

        if is_dir
            && let Some(ctx) = drag_ctx.as_ref()
            && visited_dirs.insert(entry.path.clone())
        {
            let mut stack = vec![(entry.path, safe_name)];
            while let Some((remote_dir, rel_dir)) = stack.pop() {
                let children = ctx
                    .backend
                    .list_dir(&remote_dir)
                    .await
                    .map_err(|_| windows::core::Error::from(E_FAIL))?;

                let mut subdirs_to_push = Vec::new();
                for child in children {
                    let Some(child_safe) = sanitize_external_drag_component(&child.name) else {
                        continue;
                    };
                    let child_rel = format!(r"{rel_dir}\{child_safe}");
                    validate_rel_path_len(&child_rel)?;
                    let child_is_dir = child.kind.is_dir_like();
                    out.push(ResolvedVirtualEntry {
                        relative_path: child_rel.clone(),
                        file_name: child_safe,
                        remote_path: child.path.clone(),
                        is_dir: child_is_dir,
                        size: if child_is_dir { 0 } else { child.size },
                        modified_unix: child.modified_unix,
                    });
                    if child_is_dir && visited_dirs.insert(child.path.clone()) {
                        subdirs_to_push.push((child.path, child_rel));
                    }
                }
                for sub in subdirs_to_push.into_iter().rev() {
                    stack.push(sub);
                }
            }
        }
    }

    Ok(out)
}

fn expand_remote_entries_blocking(
    selected: &[FileEntry],
    drag_ctx: Option<&RemoteDragContext>,
) -> windows::core::Result<Vec<ResolvedVirtualEntry>> {
    let selected_owned = selected.to_vec();
    let ctx_owned = drag_ctx.cloned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    tokio_runtime().spawn(async move {
        let res = expand_remote_entries_async(selected_owned, ctx_owned).await;
        let _ = tx.send(res);
    });
    rx.recv().map_err(|_| windows::core::Error::from(E_FAIL))?
}

unsafe fn build_file_group_descriptor_hglobal(
    entries: &[ResolvedVirtualEntry],
) -> windows::core::Result<HGLOBAL> {
    let count = entries.len();
    let total_bytes = size_of::<u32>() + count.max(1) * size_of::<FILEDESCRIPTORW>();
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)? };
    let ptr = unsafe { GlobalLock(hglobal) } as *mut u8;
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(E_OUTOFMEMORY.into());
    }

    unsafe {
        std::ptr::write_unaligned(ptr as *mut u32, count as u32);
        for (idx, entry) in entries.iter().enumerate() {
            let mut flags = (FD_ATTRIBUTES.0 | FD_UNICODE.0) as u32;
            let attrs = if entry.is_dir {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                flags |= FD_FILESIZE.0 as u32;
                FILE_ATTRIBUTE_NORMAL.0
            };

            let mut ft_write = FILETIME::default();
            if let Some(secs) = entry.modified_unix
                && let Some(ft) = unix_secs_to_filetime(secs)
            {
                ft_write = ft;
                flags |= FD_WRITESTIME.0 as u32;
            }

            let mut c_file_name = [0u16; 260];
            for (pos, unit) in entry
                .relative_path
                .encode_utf16()
                .take(MAX_DESCRIPTOR_UTF16_LEN)
                .enumerate()
            {
                c_file_name[pos] = unit;
            }

            let fd = FILEDESCRIPTORW {
                dwFlags: flags,
                dwFileAttributes: attrs,
                ftLastWriteTime: ft_write,
                nFileSizeHigh: if entry.is_dir {
                    0
                } else {
                    (entry.size >> 32) as u32
                },
                nFileSizeLow: if entry.is_dir {
                    0
                } else {
                    (entry.size & 0xFFFF_FFFF) as u32
                },
                cFileName: c_file_name,
                ..Default::default()
            };

            let dst = ptr.add(size_of::<u32>() + idx * size_of::<FILEDESCRIPTORW>())
                as *mut FILEDESCRIPTORW;
            std::ptr::write_unaligned(dst, fd);
        }
        let _ = GlobalUnlock(hglobal);
    }

    Ok(hglobal)
}

pub struct RemoteFileDataObject {
    selected_entries: Vec<FileEntry>,
    drag_ctx: Option<RemoteDragContext>,
    async_mode: AtomicBool,
    in_operation: AtomicBool,
    expanded_cache: OnceLock<windows::core::Result<Vec<ResolvedVirtualEntry>>>,
    bag: Mutex<HashMap<(u16, u32, i32, u32), StoredMedium>>,
}

implement_com_object!(pub RemoteFileDataObject => RemoteFileDataObject_Impl {
    iface0: IDataObject => IDataObject_Vtbl,
    iface1: IDataObjectAsyncCapability => IDataObjectAsyncCapability_Vtbl
});

impl RemoteFileDataObject {
    fn new(selected_entries: Vec<FileEntry>, drag_ctx: Option<RemoteDragContext>) -> Self {
        Self {
            selected_entries,
            drag_ctx,
            async_mode: AtomicBool::new(true),
            in_operation: AtomicBool::new(false),
            expanded_cache: OnceLock::new(),
            bag: Mutex::new(HashMap::new()),
        }
    }

    fn resolve_descriptor_entries(&self) -> windows::core::Result<Vec<ResolvedVirtualEntry>> {
        if self.in_operation.load(Ordering::Acquire) {
            let cached = self.expanded_cache.get_or_init(|| {
                expand_remote_entries_blocking(&self.selected_entries, self.drag_ctx.as_ref())
            });
            cached.clone()
        } else {
            build_stage1_entries(&self.selected_entries)
        }
    }

    fn remote_paths_bytes(&self) -> Vec<u8> {
        self.selected_entries
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes()
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IDataObject_Impl for RemoteFileDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let fmt = unsafe { &*pformatetcin };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT.into());
        }

        let cf = fmt.cfFormat;
        if cf == cf_rustduck_source_pane() {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            let hglobal = unsafe { alloc_hglobal_bytes(&[2u8])? };
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if cf == cf_rustduck_remote_paths() {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            let bytes = self.remote_paths_bytes();
            let hglobal = unsafe { alloc_hglobal_bytes(&bytes)? };
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if cf == cf_file_group_descriptor_w() {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex != -1 {
                return Err(DV_E_LINDEX.into());
            }
            let entries = self.resolve_descriptor_entries()?;
            let hglobal = unsafe { build_file_group_descriptor_hglobal(&entries)? };
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        if cf == cf_file_contents() {
            if (fmt.tymed & TYMED_ISTREAM.0 as u32) == 0 {
                return Err(DV_E_TYMED.into());
            }
            if fmt.lindex < 0 {
                return Err(DV_E_LINDEX.into());
            }
            let entries = self.resolve_descriptor_entries()?;
            let Some(entry) = entries.get(fmt.lindex as usize) else {
                return Err(DV_E_LINDEX.into());
            };
            if entry.is_dir {
                return Err(E_INVALIDARG.into());
            }
            let stream: IStream = RemoteDownloadStream::new(
                entry.clone(),
                self.drag_ctx.clone(),
                i18n().external_target_explorer().to_string(),
            )
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }

        let guard = self.bag.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
        let mut saw_cf = false;
        let mut saw_tymed = false;
        for (key, stored) in guard.iter() {
            if key.0 == fmt.cfFormat && key.3 == fmt.dwAspect {
                saw_cf = true;
                if (key.1 & fmt.tymed) != 0 {
                    saw_tymed = true;
                    if key.2 == fmt.lindex || fmt.lindex == -1 || key.2 == -1 {
                        return unsafe { clone_stgmedium(&stored.medium) };
                    }
                }
            }
        }
        if !saw_cf {
            Err(DV_E_FORMATETC.into())
        } else if !saw_tymed {
            Err(DV_E_TYMED.into())
        } else {
            Err(DV_E_LINDEX.into())
        }
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        let fmt = unsafe { &*pformatetc };
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }

        let cf = fmt.cfFormat;
        if cf == cf_rustduck_source_pane()
            || cf == cf_rustduck_remote_paths()
            || cf == cf_file_group_descriptor_w()
        {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) == 0 {
                return DV_E_TYMED;
            }
            if fmt.lindex != -1 {
                return DV_E_LINDEX;
            }
            return S_OK;
        }

        if cf == cf_file_contents() {
            if (fmt.tymed & TYMED_ISTREAM.0 as u32) == 0 {
                return DV_E_TYMED;
            }
            if fmt.lindex < -1 {
                return DV_E_LINDEX;
            }
            if self.selected_entries.is_empty() {
                return DV_E_FORMATETC;
            }
            return S_OK;
        }

        let Ok(guard) = self.bag.lock() else {
            return E_FAIL;
        };
        let mut saw_cf = false;
        let mut saw_tymed = false;
        for key in guard.keys() {
            if key.0 == fmt.cfFormat && key.3 == fmt.dwAspect {
                saw_cf = true;
                if (key.1 & fmt.tymed) != 0 {
                    saw_tymed = true;
                    if key.2 == fmt.lindex || fmt.lindex == -1 || key.2 == -1 {
                        return S_OK;
                    }
                }
            }
        }
        if !saw_cf {
            DV_E_FORMATETC
        } else if !saw_tymed {
            DV_E_TYMED
        } else {
            DV_E_LINDEX
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            if !pformatectin.is_null() {
                unsafe {
                    *pformatetcout = *pformatectin;
                    (*pformatetcout).ptd = null_mut();
                }
            } else {
                return E_INVALIDARG;
            }
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        pformatetc: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: BOOL,
    ) -> windows::core::Result<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let fmt = unsafe { &*pformatetc };
        let med = unsafe { &*pmedium };
        if med.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        if fmt.tymed != 0 && (fmt.tymed & med.tymed) == 0 {
            return Err(DV_E_TYMED.into());
        }

        let stored = if frelease.as_bool() {
            StoredMedium {
                medium: unsafe { std::ptr::read(med) },
            }
        } else {
            StoredMedium {
                medium: unsafe { clone_stgmedium(med)? },
            }
        };

        let key = (fmt.cfFormat, med.tymed, fmt.lindex, fmt.dwAspect);
        let replaced = {
            let mut guard = self.bag.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
            guard.insert(key, stored)
        };
        drop(replaced);
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }

        let mut formats = vec![
            FORMATETC {
                cfFormat: cf_file_group_descriptor_w(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
            FORMATETC {
                cfFormat: cf_file_contents(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_ISTREAM.0 as u32,
            },
            FORMATETC {
                cfFormat: cf_rustduck_source_pane(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
            FORMATETC {
                cfFormat: cf_rustduck_remote_paths(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
        ];

        if let Ok(guard) = self.bag.lock() {
            for &(cf, tymed, lindex, aspect) in guard.keys() {
                if !formats.iter().any(|f| {
                    f.cfFormat == cf
                        && f.tymed == tymed
                        && f.lindex == lindex
                        && f.dwAspect == aspect
                }) {
                    formats.push(FORMATETC {
                        cfFormat: cf,
                        ptd: null_mut(),
                        dwAspect: aspect,
                        lindex,
                        tymed,
                    });
                }
            }
        }

        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for RemoteFileDataObject_Impl {
    fn SetAsyncMode(&self, fdoopasync: BOOL) -> windows::core::Result<()> {
        self.async_mode.store(fdoopasync.as_bool(), Ordering::SeqCst);
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(BOOL::from(self.async_mode.load(Ordering::SeqCst)))
    }

    fn StartOperation(&self, _pbcreserved: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.in_operation.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(BOOL::from(self.in_operation.load(Ordering::SeqCst)))
    }

    fn EndOperation(
        &self,
        _hresult: HRESULT,
        _pbcreserved: Ref<IBindCtx>,
        _dweffects: u32,
    ) -> windows::core::Result<()> {
        self.in_operation.store(false, Ordering::SeqCst);
        Ok(())
    }
}

pub fn build_remote_data_object(
    selected_entries: Vec<FileEntry>,
    drag_ctx: Option<RemoteDragContext>,
) -> IDataObject {
    RemoteFileDataObject::new(selected_entries, drag_ctx).into()
}

struct StreamState {
    reader: Option<TrackedDownloadReader>,
    bytes_read: u64,
    lookahead: Option<u8>,
    eof: bool,
    terminal_error: Option<HRESULT>,
}

struct RemoteDownloadStream {
    entry: ResolvedVirtualEntry,
    drag_ctx: Option<RemoteDragContext>,
    dest_display_label: String,
    state: Mutex<StreamState>,
}

implement_com_object!(RemoteDownloadStream => RemoteDownloadStream_Impl {
    iface0: IStream => IStream_Vtbl
});

impl RemoteDownloadStream {
    fn new(
        entry: ResolvedVirtualEntry,
        drag_ctx: Option<RemoteDragContext>,
        dest_display_label: String,
    ) -> Self {
        Self {
            entry,
            drag_ctx,
            dest_display_label,
            state: Mutex::new(StreamState {
                reader: None,
                bytes_read: 0,
                lookahead: None,
                eof: false,
                terminal_error: None,
            }),
        }
    }
}

fn ensure_reader_opened(
    state: &mut StreamState,
    entry: &ResolvedVirtualEntry,
    drag_ctx: Option<&RemoteDragContext>,
    dest_display_label: &str,
) -> Result<(), HRESULT> {
    if state.reader.is_some() {
        return Ok(());
    }
    let Some(ctx) = drag_ctx else {
        state.terminal_error = Some(E_FAIL);
        return Err(E_FAIL);
    };
    let reader = ctx.transfer_manager.open_tracked_download_reader(
        Arc::clone(&ctx.backend),
        entry.remote_path.clone(),
        entry.file_name.clone(),
        entry.size,
        dest_display_label.to_string(),
    );
    state.reader = Some(reader);
    Ok(())
}

fn probe_eof_if_at_declared_size(
    state: &mut StreamState,
    declared_size: u64,
) -> Result<(), HRESULT> {
    if state.eof || state.lookahead.is_some() || state.bytes_read < declared_size {
        return Ok(());
    }
    let Some(reader) = state.reader.as_mut() else {
        return Ok(());
    };
    let mut probe = [0u8; 1];
    match reader.read_chunk(&mut probe) {
        Ok(0) => {
            state.eof = true;
            Ok(())
        }
        Ok(1) => {
            state.lookahead = Some(probe[0]);
            Ok(())
        }
        Ok(_) => unreachable!(),
        Err(TrackedStreamError::Cancelled) => {
            let hr = HRESULT::from_win32(ERROR_CANCELLED.0);
            state.terminal_error = Some(hr);
            state.reader = None;
            Err(hr)
        }
        Err(TrackedStreamError::Failed(_)) => {
            state.terminal_error = Some(E_FAIL);
            state.reader = None;
            Err(E_FAIL)
        }
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl ISequentialStream_Impl for RemoteDownloadStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if !pcbread.is_null() {
            unsafe {
                *pcbread = 0;
            }
        }
        if cb == 0 {
            return S_OK;
        }
        if pv.is_null() {
            return STG_E_INVALIDPOINTER;
        }

        let Ok(mut state) = self.state.lock() else {
            return E_FAIL;
        };
        if let Some(err_hr) = state.terminal_error {
            return err_hr;
        }
        if state.eof {
            return S_FALSE;
        }

        if let Err(hr) = ensure_reader_opened(
            &mut state,
            &self.entry,
            self.drag_ctx.as_ref(),
            &self.dest_display_label,
        ) {
            return hr;
        }

        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let mut total_read = 0usize;
        if let Some(b) = state.lookahead.take() {
            out[0] = b;
            total_read = 1;
            state.bytes_read = state.bytes_read.saturating_add(1);
        }

        while total_read < out.len() {
            let chunk_res = state
                .reader
                .as_mut()
                .expect("reader initialized")
                .read_chunk(&mut out[total_read..]);
            match chunk_res {
                Ok(0) => {
                    state.eof = true;
                    break;
                }
                Ok(n) => {
                    total_read += n;
                    state.bytes_read = state.bytes_read.saturating_add(n as u64);
                }
                Err(TrackedStreamError::Cancelled) => {
                    let hr = HRESULT::from_win32(ERROR_CANCELLED.0);
                    state.terminal_error = Some(hr);
                    state.reader = None;
                    return hr;
                }
                Err(TrackedStreamError::Failed(_)) => {
                    state.terminal_error = Some(E_FAIL);
                    state.reader = None;
                    return E_FAIL;
                }
            }
        }

        if let Err(hr) = probe_eof_if_at_declared_size(&mut state, self.entry.size) {
            return hr;
        }

        if !pcbread.is_null() {
            unsafe {
                *pcbread = total_read as u32;
            }
        }
        if total_read == out.len() {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Write(&self, _pv: *const c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IStream_Impl for RemoteDownloadStream_Impl {
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> windows::core::Result<()> {
        let state = self
            .state
            .lock()
            .map_err(|_| windows::core::Error::from(E_FAIL))?;
        let new_pos = match dworigin {
            STREAM_SEEK_CUR if dlibmove == 0 => state.bytes_read,
            STREAM_SEEK_SET if dlibmove == 0 && state.bytes_read == 0 => 0,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        if !plibnewposition.is_null() {
            unsafe {
                *plibnewposition = new_pos;
            }
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(
        &self,
        pstm: Ref<IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> windows::core::Result<()> {
        let Some(dst) = pstm.as_ref() else {
            return Err(STG_E_INVALIDPOINTER.into());
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut total_read = 0u64;
        let mut total_written = 0u64;

        while total_read < cb {
            let req = (cb - total_read).min(buf.len() as u64) as u32;
            let mut n_read = 0u32;
            let hr = ISequentialStream_Impl::Read(
                self,
                buf.as_mut_ptr() as *mut c_void,
                req,
                &mut n_read,
            );
            if hr.is_err() {
                return Err(hr.into());
            }
            if n_read == 0 {
                break;
            }
            total_read = total_read.saturating_add(n_read as u64);

            let mut offset = 0usize;
            let n_read_usize = n_read as usize;
            while offset < n_read_usize {
                let mut n_written = 0u32;
                let whr = unsafe {
                    dst.Write(
                        buf[offset..n_read_usize].as_ptr() as *const c_void,
                        (n_read_usize - offset) as u32,
                        Some(&mut n_written),
                    )
                };
                if whr.is_err() {
                    return Err(whr.into());
                }
                if n_written == 0 {
                    return Err(E_FAIL.into());
                }
                offset += n_written as usize;
                total_written = total_written.saturating_add(n_written as u64);
            }
        }

        if cb == 0 && self.entry.size == 0 {
            let mut state = self
                .state
                .lock()
                .map_err(|_| windows::core::Error::from(E_FAIL))?;
            if let Some(err_hr) = state.terminal_error {
                return Err(err_hr.into());
            }
            if !state.eof {
                ensure_reader_opened(
                    &mut state,
                    &self.entry,
                    self.drag_ctx.as_ref(),
                    &self.dest_display_label,
                )
                .map_err(windows::core::Error::from)?;
                probe_eof_if_at_declared_size(&mut state, self.entry.size)
                    .map_err(windows::core::Error::from)?;
            }
        }

        if !pcbread.is_null() {
            unsafe {
                *pcbread = total_read;
            }
        }
        if !pcbwritten.is_null() {
            unsafe {
                *pcbwritten = total_written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: &LOCKTYPE,
    ) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        if pstatstg.is_null() {
            return Err(STG_E_INVALIDPOINTER.into());
        }
        let mut stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.entry.size,
            ..Default::default()
        };
        if let Some(secs) = self.entry.modified_unix
            && let Some(ft) = unix_secs_to_filetime(secs)
        {
            stat.mtime = ft;
        }
        if (grfstatflag.0 & STATFLAG_NONAME.0) == 0 {
            let wide: Vec<u16> = self
                .entry
                .file_name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let byte_len = wide.len() * size_of::<u16>();
            let raw = unsafe { CoTaskMemAlloc(byte_len) } as *mut u16;
            if raw.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());
            }
            stat.pwcsName = PWSTR(raw);
        }
        unsafe {
            *pstatstg = stat;
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

unsafe fn build_fallback_drag_bitmap(
    fallback_icon_list: isize,
    fallback_icon_idx: i32,
    primary_label: &str,
    total_count: usize,
    ui_font: isize,
) -> Option<(HBITMAP, *mut c_void, i32, i32)> {
    let label = if total_count > 1 {
        format!("{primary_label} ({total_count})")
    } else if primary_label.is_empty() {
        "Item".to_string()
    } else {
        primary_label.to_string()
    };

    unsafe {
        let hdc_screen = GetDC(None);
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        if hdc_mem.0.is_null() {
            ReleaseDC(None, hdc_screen);
            return None;
        }

        let prev_font = if ui_font != 0 {
            Some(SelectObject(hdc_mem, HGDIOBJ(ui_font as *mut c_void)))
        } else {
            None
        };

        let mut wide: Vec<u16> = label.encode_utf16().collect();
        let mut calc_rc = RECT::default();
        if !wide.is_empty() {
            let _ = DrawTextW(
                hdc_mem,
                &mut wide,
                &mut calc_rc,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
            );
        }

        let has_icon = fallback_icon_list != 0 && fallback_icon_idx >= 0;
        let icon_pad_x = 8i32;
        let icon_sz = if has_icon { 16i32 } else { 0i32 };
        let icon_gap = if has_icon { 6i32 } else { 0i32 };
        let right_pad = 10i32;
        let text_w = (calc_rc.right - calc_rc.left).clamp(24, 220);
        let text_h = (calc_rc.bottom - calc_rc.top).clamp(16, 28);
        let width = (icon_pad_x + icon_sz + icon_gap + text_w + right_pad).clamp(96, 280);
        let height = (text_h + 10).clamp(26, 40);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(hdc_mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            if let Some(old_f) = prev_font {
                let _ = SelectObject(hdc_mem, old_f);
            }
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            if let Some(old_f) = prev_font {
                let _ = SelectObject(hdc_mem, old_f);
            }
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return None;
        }

        let old_bm = SelectObject(hdc_mem, HGDIOBJ(hbmp.0));
        {
            let pixels =
                std::slice::from_raw_parts_mut(bits as *mut u32, (width * height) as usize);
            const BG_ARGB: u32 = 0xFF_F4F6FA;
            const BORDER_ARGB: u32 = 0xFF_CBD5E1;
            for y in 0..height {
                for x in 0..width {
                    let is_border = x == 0 || y == 0 || x == width - 1 || y == height - 1;
                    pixels[(y * width + x) as usize] =
                        if is_border { BORDER_ARGB } else { BG_ARGB };
                }
            }
        }

        if has_icon {
            let _ = ImageList_Draw(
                HIMAGELIST(fallback_icon_list),
                fallback_icon_idx,
                hdc_mem,
                icon_pad_x,
                (height - icon_sz) / 2,
                ILD_TRANSPARENT,
            );
        }

        if !wide.is_empty() {
            let _ = SetBkMode(hdc_mem, TRANSPARENT);
            let _ = SetTextColor(hdc_mem, COLORREF(0x003B_291E));
            let mut text_rc = RECT {
                left: icon_pad_x + icon_sz + icon_gap,
                top: 2,
                right: (width - right_pad).max(icon_pad_x + icon_sz + icon_gap),
                bottom: height - 2,
            };
            let _ = DrawTextW(
                hdc_mem,
                &mut wide,
                &mut text_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }

        if let Some(old_f) = prev_font {
            let _ = SelectObject(hdc_mem, old_f);
        }
        let _ = GdiFlush();
        let _ = SelectObject(hdc_mem, old_bm);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);

        // GDI text/icon routines zero out the alpha byte of touched pixels on 32-bpp DIBs.
        // Mutate `bits` only after GdiFlush() and deselection from `hdc_mem` so queued GDI
        // draws cannot overwrite alpha back to 0x00 and no `&mut [u32]` aliases FFI writes.
        {
            let pixels =
                std::slice::from_raw_parts_mut(bits as *mut u32, (width * height) as usize);
            for px in pixels.iter_mut() {
                *px |= 0xFF00_0000;
            }
        }

        Some((hbmp, bits, width, height))
    }
}

/// Attaches a system drag ghost (`CLSID_DragDropHelper` -> `IDragSourceHelper`) to `data_obj`,
/// falling back to a 32-bpp ARGB `SHDRAGIMAGE` bitmap (`CLR_NONE`) when `InitializeFromWindow` is unavailable.
///
/// Note: `DSH_ALLOWDROPDESCRIPTIONTEXT` is intentionally NOT pre-enabled here because Windows 11
/// `explorer.exe` stamps opaque `0xFF000000` black over transparent `DROPDESCRIPTION` text regions
/// on non-card cross-process drag images. Instead, `PaneDropTarget` enables `DROPDESCRIPTION` text
/// only while hovering an accepted Rustduck pane and disables it on `DragLeave`.
///
/// # Safety
/// Must be called on an OLE-initialized thread with valid Win32 `HWND`, `HIMAGELIST`, and `HFONT`
/// handles (or `0`/default when testing bitmap fallback).
#[allow(clippy::too_many_arguments)]
pub unsafe fn attach_system_drag_image(
    lv_hwnd: HWND,
    pt_client: POINT,
    data_obj: &IDataObject,
    fallback_icon_list: isize,
    fallback_icon_idx: i32,
    primary_label: &str,
    total_count: usize,
    ui_font: isize,
) {
    let Ok(helper) = (unsafe {
        CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
    }) else {
        return;
    };

    if !lv_hwnd.0.is_null()
        && unsafe { helper.InitializeFromWindow(Some(lv_hwnd), Some(&pt_client), data_obj) }.is_ok()
    {
        return;
    }

    let Some((hbmp, _bits, width, height)) = (unsafe {
        build_fallback_drag_bitmap(
            fallback_icon_list,
            fallback_icon_idx,
            primary_label,
            total_count,
            ui_font,
        )
    }) else {
        return;
    };

    unsafe {
        let shdi = SHDRAGIMAGE {
            sizeDragImage: SIZE {
                cx: width,
                cy: height,
            },
            ptOffset: POINT {
                x: 16.min(width / 2),
                y: height / 2,
            },
            hbmpDragImage: hbmp,
            // CLR_NONE (0xFFFF_FFFF) instructs IDragSourceHelper::InitializeFromBitmap to preserve
            // the 32-bpp DIB's per-pixel alpha channel instead of color-keying.
            crColorKey: COLORREF(0xFFFF_FFFF),
        };
        if helper.InitializeFromBitmap(&shdi, data_obj).is_err() {
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
        }
    }
}

fn write_utf16_fixed<const N: usize>(dst: &mut [u16; N], s: &str) {
    dst.fill(0);
    for (i, unit) in s.encode_utf16().take(N.saturating_sub(1)).enumerate() {
        dst[i] = unit;
    }
}

/// Writes `CFSTR_DROPDESCRIPTION` onto `data_obj` (best-effort if the source rejects `SetData`).
///
/// # Safety
/// `data_obj` must be a valid COM `IDataObject` on the current apartment.
pub unsafe fn write_drop_description(
    data_obj: &IDataObject,
    img_type: DROPIMAGETYPE,
    message: &str,
    insert: &str,
) {
    let mut sz_message = [0u16; 260];
    let mut sz_insert = [0u16; 260];
    write_utf16_fixed(&mut sz_message, message);
    write_utf16_fixed(&mut sz_insert, insert);
    let desc = DROPDESCRIPTION {
        r#type: img_type,
        szMessage: sz_message,
        szInsert: sz_insert,
    };
    let bytes = unsafe {
        std::slice::from_raw_parts(
            &desc as *const DROPDESCRIPTION as *const u8,
            size_of::<DROPDESCRIPTION>(),
        )
    };
    let _ = unsafe { set_hglobal_bytes(data_obj, cf_drop_description(), bytes) };
}

/// Resets `CFSTR_DROPDESCRIPTION` on `data_obj` to `DROPIMAGE_INVALID` with empty strings.
///
/// # Safety
/// `data_obj` must be a valid COM `IDataObject` on the current apartment.
pub unsafe fn clear_drop_description(data_obj: &IDataObject) {
    unsafe {
        write_drop_description(data_obj, DROPIMAGE_INVALID, "", "");
    }
}

unsafe fn set_u32_format(data_obj: &IDataObject, cf_format: u16, value: u32) {
    let _ = unsafe { set_hglobal_bytes(data_obj, cf_format, &value.to_le_bytes()) };
}

unsafe fn enable_internal_drop_description(
    data_obj: &IDataObject,
    img_type: DROPIMAGETYPE,
    message: &str,
    insert: &str,
) {
    unsafe {
        set_u32_format(
            data_obj,
            cf_drag_source_helper_flags(),
            DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32,
        );
        set_u32_format(data_obj, cf_disable_drag_text(), 0);
        write_drop_description(data_obj, img_type, message, insert);
    }
}

unsafe fn reset_pane_drop_description(data_obj: &IDataObject) {
    let is_rustduck_source = read_source_pane_marker(data_obj).is_some();
    unsafe {
        if is_rustduck_source {
            set_u32_format(data_obj, cf_drag_source_helper_flags(), 0);
            set_u32_format(data_obj, cf_disable_drag_text(), 1);
        }
        clear_drop_description(data_obj);
    }
}

fn has_hdrop_format(data_obj: &IDataObject) -> bool {
    let fmt = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    unsafe { data_obj.QueryGetData(&fmt) == S_OK }
}

unsafe fn set_listview_drop_hilite(lv_hwnd: HWND, row: i32, hilited: bool) {
    if row < 0 || lv_hwnd.0.is_null() {
        return;
    }
    let lvi = LVITEMW {
        stateMask: LVIS_DROPHILITED,
        state: if hilited {
            LVIS_DROPHILITED
        } else {
            LIST_VIEW_ITEM_STATE_FLAGS(0)
        },
        ..Default::default()
    };
    unsafe {
        SendMessageW(
            lv_hwnd,
            LVM_SETITEMSTATE,
            Some(WPARAM(row as usize)),
            Some(LPARAM(&lvi as *const _ as isize)),
        );
    }
}

struct DropTargetUiState {
    drop_helper: Option<IDropTargetHelper>,
    helper_init_attempted: bool,
    hilited_row: i32,
    last_data_obj: Option<IDataObject>,
}

struct DropEvaluation {
    accepted: bool,
    hilite_row: i32,
    dest_dir: Option<String>,
}

/// OLE `IDropTarget` implementation attached to each native `SysListView32` pane.
pub struct PaneDropTarget {
    lv_hwnd: isize,
    target_is_local: bool,
    state: Weak<Mutex<HostInner>>,
    ui: Mutex<DropTargetUiState>,
}

implement_com_object!(pub PaneDropTarget => PaneDropTarget_Impl {
    iface0: IDropTarget => IDropTarget_Vtbl
});

impl PaneDropTarget {
    pub(super) fn new(
        lv_hwnd: isize,
        target_is_local: bool,
        state: Weak<Mutex<HostInner>>,
    ) -> Self {
        Self {
            lv_hwnd,
            target_is_local,
            state,
            ui: Mutex::new(DropTargetUiState {
                drop_helper: None,
                helper_init_attempted: false,
                hilited_row: -1,
                last_data_obj: None,
            }),
        }
    }

    fn lv_hwnd(&self) -> HWND {
        HWND(self.lv_hwnd as *mut c_void)
    }

    fn ensure_drop_helper(&self) -> Option<IDropTargetHelper> {
        let mut ui = self.ui.lock().ok()?;
        if !ui.helper_init_attempted {
            ui.helper_init_attempted = true;
            ui.drop_helper = unsafe {
                CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        ui.drop_helper.clone()
    }

    fn set_hilited_row(&self, new_row: i32) {
        let prev_row = {
            let Ok(mut ui) = self.ui.lock() else {
                return;
            };
            if ui.hilited_row == new_row {
                return;
            }
            let prev = ui.hilited_row;
            ui.hilited_row = new_row;
            prev
        };
        let lv_hwnd = self.lv_hwnd();
        if lv_hwnd.0.is_null() {
            return;
        }
        if prev_row >= 0 {
            unsafe {
                set_listview_drop_hilite(lv_hwnd, prev_row, false);
            }
        }
        if new_row >= 0 {
            unsafe {
                set_listview_drop_hilite(lv_hwnd, new_row, true);
            }
        }
    }

    fn evaluate_target(&self, data_obj: Option<&IDataObject>, pt: &POINTL) -> DropEvaluation {
        let Some(state) = self.state.upgrade() else {
            return DropEvaluation {
                accepted: false,
                hilite_row: -1,
                dest_dir: None,
            };
        };

        let lv_hwnd = self.lv_hwnd();
        let hit_row = if lv_hwnd.0.is_null() {
            -1
        } else {
            let mut client_pt = POINT { x: pt.x, y: pt.y };
            let _ = unsafe { ScreenToClient(lv_hwnd, &mut client_pt) };
            let mut hti = LVHITTESTINFO {
                pt: client_pt,
                ..Default::default()
            };
            unsafe {
                SendMessageW(
                    lv_hwnd,
                    LVM_HITTEST,
                    Some(WPARAM(0)),
                    Some(LPARAM(&mut hti as *mut _ as isize)),
                )
                .0 as i32
            }
        };

        let source_is_local = data_obj.and_then(read_source_pane_marker);
        let has_external_files = if source_is_local.is_none() {
            data_obj.is_some_and(has_hdrop_format)
        } else {
            false
        };

        let guard = state.lock().unwrap();
        let pane = if self.target_is_local {
            &guard.left
        } else {
            &guard.right
        };
        let hovered_entry = if hit_row >= 0 {
            match map_row_index_to_entry(hit_row as usize, pane.has_parent, &pane.entries) {
                Some(Ok(e)) => Some(e),
                _ => None,
            }
        } else {
            None
        };
        let unwritable_root = is_unwritable_pane_root(
            self.target_is_local,
            true,
            &pane.current_path,
            pane.remote_protocol,
            &pane.entries,
        );
        let accepted = can_accept_pane_drop(
            self.target_is_local,
            source_is_local,
            has_external_files,
            unwritable_root,
            hovered_entry,
        );
        if accepted {
            let hilite_row = if hovered_entry.is_some_and(|e| e.kind.is_dir_like()) {
                hit_row
            } else {
                -1
            };
            let dest_dir =
                resolve_drop_destination_dir(&pane.current_path, hovered_entry, self.target_is_local);
            DropEvaluation {
                accepted: true,
                hilite_row,
                dest_dir: Some(dest_dir),
            }
        } else {
            DropEvaluation {
                accepted: false,
                hilite_row: -1,
                dest_dir: None,
            }
        }
    }

    fn apply_hover_feedback(
        &self,
        data_obj: Option<&IDataObject>,
        eval: &DropEvaluation,
    ) -> DROPEFFECT {
        self.set_hilited_row(eval.hilite_row);
        let effect = if eval.accepted {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        if let Some(obj) = data_obj {
            if let Some(dest_dir) = eval.dest_dir.as_deref() {
                let label = format_drop_target_label(dest_dir);
                unsafe {
                    enable_internal_drop_description(
                        obj,
                        DROPIMAGE_COPY,
                        i18n().drag_copy_to_template(),
                        &label,
                    );
                }
            } else {
                unsafe {
                    reset_pane_drop_description(obj);
                }
            }
        }
        effect
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IDropTarget_Impl for PaneDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        if pdweffect.is_null() {
            return Err(E_POINTER.into());
        }
        let Some(data_obj) = pdataobj.as_ref().cloned() else {
            self.set_hilited_row(-1);
            unsafe {
                *pdweffect = DROPEFFECT_NONE;
            }
            return Err(E_INVALIDARG.into());
        };

        if let Ok(mut ui) = self.ui.lock() {
            ui.last_data_obj = Some(data_obj.clone());
        }

        let eval = self.evaluate_target(Some(&data_obj), pt);
        let effect = self.apply_hover_feedback(Some(&data_obj), &eval);
        unsafe {
            *pdweffect = effect;
        }
        if let Some(helper) = self.ensure_drop_helper() {
            let win_pt = POINT { x: pt.x, y: pt.y };
            let _ = unsafe { helper.DragEnter(self.lv_hwnd(), &data_obj, &win_pt, effect) };
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        if pdweffect.is_null() {
            return Err(E_POINTER.into());
        }
        let data_obj = self
            .ui
            .lock()
            .ok()
            .and_then(|ui| ui.last_data_obj.clone());
        let eval = self.evaluate_target(data_obj.as_ref(), pt);
        let effect = self.apply_hover_feedback(data_obj.as_ref(), &eval);
        unsafe {
            *pdweffect = effect;
        }
        if let Some(helper) = self.ensure_drop_helper() {
            let win_pt = POINT { x: pt.x, y: pt.y };
            let _ = unsafe { helper.DragOver(&win_pt, effect) };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.set_hilited_row(-1);
        let last_obj = self
            .ui
            .lock()
            .ok()
            .and_then(|mut ui| ui.last_data_obj.take());
        if let Some(ref obj) = last_obj {
            unsafe {
                reset_pane_drop_description(obj);
            }
        }
        if let Some(helper) = self.ensure_drop_helper() {
            let _ = unsafe { helper.DragLeave() };
        }
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        self.set_hilited_row(-1);
        let cached_obj = self
            .ui
            .lock()
            .ok()
            .and_then(|mut ui| ui.last_data_obj.take());
        if pdweffect.is_null() {
            if let Some(ref prev) = cached_obj {
                unsafe {
                    reset_pane_drop_description(prev);
                }
            }
            return Err(E_POINTER.into());
        }
        let Some(data_obj) = pdataobj.as_ref().cloned() else {
            if let Some(ref prev) = cached_obj {
                unsafe {
                    reset_pane_drop_description(prev);
                }
            }
            unsafe {
                *pdweffect = DROPEFFECT_NONE;
            }
            return Err(E_INVALIDARG.into());
        };

        let eval = self.evaluate_target(Some(&data_obj), pt);
        let source_paths = if eval.accepted {
            if self.target_is_local {
                read_remote_paths_from_data_object(&data_obj)
            } else {
                read_hdrop_paths_from_data_object(&data_obj)
            }
        } else {
            Vec::new()
        };
        let effect = if eval.accepted && !source_paths.is_empty() {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };

        unsafe {
            reset_pane_drop_description(&data_obj);
            *pdweffect = effect;
        }
        if let Some(helper) = self.ensure_drop_helper() {
            let win_pt = POINT { x: pt.x, y: pt.y };
            let _ = unsafe { helper.Drop(&data_obj, &win_pt, effect) };
        }

        if effect != DROPEFFECT_NONE
            && let Some(dest_dir) = eval.dest_dir
            && let Some(state) = self.state.upgrade()
        {
            let mut guard = state.lock().unwrap();
            guard.events.push(NativePaneEvent::FilesDropped {
                target_is_local: self.target_is_local,
                source_paths,
                target_dir_override: Some(dest_dir),
            });
        }
        Ok(())
    }
}

/// Serializes tests that exercise `shell32.dll`'s `CLSID_DragDropHelper` (`IDragSourceHelper` /
/// `IDropTargetHelper`), whose underlying `CDragDropHelper` / `SysDragImage` state in `shell32.dll`
/// is process-global and designed for a single STA UI thread rather than concurrent test threads.
#[cfg(test)]
pub(super) fn lock_shell_drag_drop_helper_for_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FileKind, TransferStatus};
    use crate::services::transfer_manager::TransferManager;
    use crate::storage::{ProgressCallback, StorageBackend};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::{ManuallyDrop, size_of};
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
    use tokio_util::sync::CancellationToken;
    use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, S_OK};
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows::Win32::System::Com::{
        DVASPECT_CONTENT, FORMATETC, IStream, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL, TYMED_ISTREAM,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize, ReleaseStgMedium};
    use windows::Win32::UI::Shell::{
        DROPIMAGE_COPY, DROPDESCRIPTION, FD_FILESIZE, FILEDESCRIPTORW,
        IDataObjectAsyncCapability,
    };
    use windows::core::Interface;

    struct OleScope(bool);

    impl OleScope {
        fn new() -> Self {
            let ok = unsafe { OleInitialize(None).is_ok() };
            Self(ok)
        }
    }

    impl Drop for OleScope {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    OleUninitialize();
                }
            }
        }
    }

    fn run_with_ole<F: FnOnce() + Send + 'static>(f: F) {
        let _dnd_lock = lock_shell_drag_drop_helper_for_test();
        std::thread::spawn(move || {
            let _ole = OleScope::new();
            f();
        })
        .join()
        .unwrap();
    }

    struct MockRemoteBackend {
        list_dir_calls: Arc<AtomicUsize>,
        dirs: HashMap<String, Vec<FileEntry>>,
        files: HashMap<String, Vec<u8>>,
        fail_files: HashMap<String, (Vec<u8>, String)>,
        deep_chain_prefix: Option<(String, usize)>,
    }

    impl MockRemoteBackend {
        fn new() -> Self {
            Self {
                list_dir_calls: Arc::new(AtomicUsize::new(0)),
                dirs: HashMap::new(),
                files: HashMap::new(),
                fail_files: HashMap::new(),
                deep_chain_prefix: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl StorageBackend for MockRemoteBackend {
        fn protocol_name(&self) -> &'static str {
            "MockSFTP"
        }

        async fn connect_and_verify(&self) -> anyhow::Result<String> {
            Ok("ok".into())
        }

        async fn list_dir(&self, path: &str) -> anyhow::Result<Vec<FileEntry>> {
            self.list_dir_calls.fetch_add(1, Ordering::SeqCst);
            if let Some((prefix, max_depth)) = &self.deep_chain_prefix
                && path.starts_with(prefix)
            {
                let depth = path.split('/').filter(|s| !s.is_empty()).count();
                if depth < *max_depth {
                    let seg = "abcdefghij_1234567890";
                    return Ok(vec![FileEntry {
                        name: seg.into(),
                        path: format!("{path}/{seg}"),
                        kind: FileKind::Directory,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    }]);
                }
                return Ok(Vec::new());
            }
            Ok(self.dirs.get(path).cloned().unwrap_or_default())
        }

        async fn create_dir(&self, _path: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn rename(&self, _from: &str, _to: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove(&self, _path: &str, _is_dir: bool) -> anyhow::Result<()> {
            Ok(())
        }

        async fn download_stream(
            &self,
            remote_path: &str,
            writer: &mut (dyn AsyncWrite + Unpin + Send),
            progress: ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            if let Some((prefix, err_msg)) = self.fail_files.get(remote_path) {
                if !prefix.is_empty() {
                    writer.write_all(prefix).await?;
                    writer.flush().await?;
                    progress(prefix.len() as u64);
                }
                return Err(anyhow::anyhow!("{err_msg}"));
            }
            let payload = self
                .files
                .get(remote_path)
                .ok_or_else(|| anyhow::anyhow!("missing mock file {remote_path}"))?;
            writer.write_all(payload).await?;
            writer.flush().await?;
            progress(payload.len() as u64);
            Ok(())
        }

        async fn upload_stream(
            &self,
            _reader: &mut (dyn AsyncRead + Unpin + Send),
            _total_size: Option<u64>,
            _remote_path: &str,
            _progress: ProgressCallback,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn utf16_slice_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    unsafe fn read_file_group_descriptor(
        data_obj: &IDataObject,
    ) -> windows::core::Result<Vec<(u32, u32, u64, String)>> {
        let fmt = FORMATETC {
            cfFormat: cf_file_group_descriptor_w(),
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let mut med = unsafe { data_obj.GetData(&fmt)? };
        assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
        let hglobal = unsafe { med.u.hGlobal };
        let size = unsafe { GlobalSize(hglobal) };
        let ptr = unsafe { GlobalLock(hglobal) } as *const u8;
        assert!(!ptr.is_null());
        assert!(size >= size_of::<u32>());

        let c_items = unsafe { std::ptr::read_unaligned(ptr as *const u32) } as usize;
        let expected_min = size_of::<u32>() + c_items * size_of::<FILEDESCRIPTORW>();
        assert!(size >= expected_min);

        let mut items = Vec::with_capacity(c_items);
        for idx in 0..c_items {
            let item_ptr = unsafe {
                ptr.add(size_of::<u32>() + idx * size_of::<FILEDESCRIPTORW>())
                    as *const FILEDESCRIPTORW
            };
            let fd = unsafe { std::ptr::read_unaligned(item_ptr) };
            let file_size = ((fd.nFileSizeHigh as u64) << 32) | (fd.nFileSizeLow as u64);
            let raw_name = fd.cFileName;
            let name = utf16_slice_to_string(&raw_name);
            items.push((fd.dwFlags, fd.dwFileAttributes, file_size, name));
        }

        unsafe {
            let _ = GlobalUnlock(hglobal);
            ReleaseStgMedium(&mut med);
        }
        Ok(items)
    }

    unsafe fn read_drop_description(data_obj: &IDataObject) -> windows::core::Result<DROPDESCRIPTION> {
        let fmt = FORMATETC {
            cfFormat: cf_drop_description(),
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let mut med = unsafe { data_obj.GetData(&fmt)? };
        assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
        let hglobal = unsafe { med.u.hGlobal };
        assert!(unsafe { GlobalSize(hglobal) } >= size_of::<DROPDESCRIPTION>());
        let ptr = unsafe { GlobalLock(hglobal) } as *const DROPDESCRIPTION;
        assert!(!ptr.is_null());
        let desc = unsafe { std::ptr::read_unaligned(ptr) };
        unsafe {
            let _ = GlobalUnlock(hglobal);
            ReleaseStgMedium(&mut med);
        }
        Ok(desc)
    }

    #[test]
    fn test_remote_data_object_set_and_get_data_roundtrips_drop_description_and_markers() {
        run_with_ole(|| {
            let entries = vec![
                FileEntry {
                    name: "alpha.txt".into(),
                    path: "/bucket/alpha.txt".into(),
                    kind: FileKind::File,
                    size: 100,
                    modified_unix: None,
                    permissions: None,
                },
                FileEntry {
                    name: "beta.bin".into(),
                    path: "/bucket/beta.bin".into(),
                    kind: FileKind::File,
                    size: 200,
                    modified_unix: None,
                    permissions: None,
                },
            ];
            let dobj = build_remote_data_object(entries, None);

            assert_eq!(read_source_pane_marker(&dobj), Some(false));
            assert_eq!(
                read_remote_paths_from_data_object(&dobj),
                vec!["/bucket/alpha.txt".to_string(), "/bucket/beta.bin".to_string()]
            );

            let mut sz_msg = [0u16; 260];
            let mut sz_ins = [0u16; 260];
            write_utf16_fixed(&mut sz_msg, "Copy to %1");
            write_utf16_fixed(&mut sz_ins, "releases");
            let desc = DROPDESCRIPTION {
                r#type: DROPIMAGE_COPY,
                szMessage: sz_msg,
                szInsert: sz_ins,
            };

            unsafe {
                let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size_of::<DROPDESCRIPTION>())
                    .expect("GlobalAlloc DROPDESCRIPTION");
                let ptr = GlobalLock(hmem) as *mut DROPDESCRIPTION;
                assert!(!ptr.is_null());
                std::ptr::write_unaligned(ptr, desc);
                let _ = GlobalUnlock(hmem);

                let fmt = FORMATETC {
                    cfFormat: cf_drop_description(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                };
                let mut med = STGMEDIUM {
                    tymed: TYMED_HGLOBAL.0 as u32,
                    u: STGMEDIUM_0 { hGlobal: hmem },
                    pUnkForRelease: ManuallyDrop::new(None),
                };
                if let Err(err) = dobj.SetData(&fmt, &med, true) {
                    ReleaseStgMedium(&mut med);
                    panic!("SetData failed: {err:?}");
                }

                // Read back twice (verifying ReleaseStgMedium on first copy doesn't invalidate stored data)
                let got1 = read_drop_description(&dobj).expect("first GetData DROPDESCRIPTION");
                let got2 = read_drop_description(&dobj).expect("second GetData DROPDESCRIPTION");
                for got in [got1, got2] {
                    let got_type = got.r#type;
                    let got_msg = got.szMessage;
                    let got_ins = got.szInsert;
                    assert_eq!(got_type, DROPIMAGE_COPY);
                    assert_eq!(utf16_slice_to_string(&got_msg), "Copy to %1");
                    assert_eq!(utf16_slice_to_string(&got_ins), "releases");
                }
            }
        });
    }

    #[test]
    fn test_remote_data_object_two_stage_descriptor_prevents_pre_drop_list_dir_and_expands_after_start_operation() {
        run_with_ole(|| {
            let mut backend = MockRemoteBackend::new();
            let list_calls = Arc::clone(&backend.list_dir_calls);
            backend.dirs.insert(
                "/root/docs".into(),
                vec![
                    FileEntry {
                        name: "..".into(),
                        path: "/root".into(),
                        kind: FileKind::Directory,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    },
                    FileEntry {
                        name: "nested.bin".into(),
                        path: "/root/docs/nested.bin".into(),
                        kind: FileKind::File,
                        size: 4096,
                        modified_unix: Some(1762336800),
                        permissions: None,
                    },
                    FileEntry {
                        name: "empty_sub".into(),
                        path: "/root/docs/empty_sub".into(),
                        kind: FileKind::Directory,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    },
                ],
            );
            backend.dirs.insert("/root/docs/empty_sub".into(), Vec::new());

            let selected = vec![
                FileEntry {
                    name: "top.txt".into(),
                    path: "/root/top.txt".into(),
                    kind: FileKind::File,
                    size: 12,
                    modified_unix: None,
                    permissions: None,
                },
                FileEntry {
                    name: "docs".into(),
                    path: "/root/docs".into(),
                    kind: FileKind::Directory,
                    size: 0,
                    modified_unix: None,
                    permissions: None,
                },
            ];

            let drag_ctx = RemoteDragContext {
                backend: Arc::new(backend),
                transfer_manager: TransferManager::new(2),
            };
            let dobj = build_remote_data_object(selected, Some(drag_ctx));

            // Pre-drop stage (InOperation == FALSE): QueryGetData + GetData must do 0 list_dir calls
            let fmt_fgd = FORMATETC {
                cfFormat: cf_file_group_descriptor_w(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            unsafe {
                assert_eq!(dobj.QueryGetData(&fmt_fgd), S_OK);
                let stage1 = read_file_group_descriptor(&dobj).expect("stage 1 GetData");
                assert_eq!(list_calls.load(Ordering::SeqCst), 0);
                assert_eq!(stage1.len(), 2);
                assert_eq!(stage1[0].3, "top.txt");
                assert_eq!(stage1[1].3, "docs");
                assert_ne!(stage1[1].1 & FILE_ATTRIBUTE_DIRECTORY.0, 0);

                // Transition to async operation via IDataObjectAsyncCapability
                let async_cap: IDataObjectAsyncCapability =
                    dobj.cast().expect("IDataObjectAsyncCapability");
                assert!(async_cap.GetAsyncMode().unwrap().as_bool());
                assert!(!async_cap.InOperation().unwrap().as_bool());
                async_cap.StartOperation(None).expect("StartOperation");
                assert!(async_cap.InOperation().unwrap().as_bool());

                let stage2 = read_file_group_descriptor(&dobj).expect("stage 2 GetData");
                let calls_after_expand = list_calls.load(Ordering::SeqCst);
                assert!(calls_after_expand > 0);
                assert_eq!(stage2.len(), 4);
                assert_eq!(stage2[0].3, "top.txt");
                assert_eq!(stage2[1].3, "docs");
                assert_ne!(stage2[1].1 & FILE_ATTRIBUTE_DIRECTORY.0, 0);
                assert_eq!(stage2[2].3, r"docs\nested.bin");
                assert_ne!(stage2[2].0 & (FD_FILESIZE.0 as u32), 0);
                assert_eq!(stage2[2].2, 4096);
                assert_eq!(stage2[3].3, r"docs\empty_sub");
                assert_ne!(stage2[3].1 & FILE_ATTRIBUTE_DIRECTORY.0, 0);
                assert!(stage2.iter().all(|item| !item.3.contains("..")));

                // Cached in OnceLock: second GetData does not re-call list_dir
                let stage2_cached = read_file_group_descriptor(&dobj).expect("cached stage 2");
                assert_eq!(stage2_cached.len(), 4);
                assert_eq!(list_calls.load(Ordering::SeqCst), calls_after_expand);
            }

            // Deep nesting > 259 UTF-16 code units must return Err(E_FAIL) cleanly
            let mut deep_backend = MockRemoteBackend::new();
            deep_backend.deep_chain_prefix = Some(("/deep".into(), 20));
            let deep_dobj = build_remote_data_object(
                vec![FileEntry {
                    name: "deep_root".into(),
                    path: "/deep".into(),
                    kind: FileKind::Directory,
                    size: 0,
                    modified_unix: None,
                    permissions: None,
                }],
                Some(RemoteDragContext {
                    backend: Arc::new(deep_backend),
                    transfer_manager: TransferManager::new(2),
                }),
            );
            unsafe {
                let async_cap: IDataObjectAsyncCapability =
                    deep_dobj.cast().expect("IDataObjectAsyncCapability");
                async_cap.StartOperation(None).expect("StartOperation");
                let res = read_file_group_descriptor(&deep_dobj);
                let err = res.expect_err("deep path > 259 UTF-16 code units must fail");
                assert_eq!(err.code(), E_FAIL);
            }
        });
    }

    #[test]
    fn test_remote_data_object_file_contents_stream_reads_bytes_and_propagates_errors() {
        run_with_ole(|| {
            let expected_payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
            let mut backend = MockRemoteBackend::new();
            backend.dirs.insert(
                "/root/docs".into(),
                vec![FileEntry {
                    name: "nested.bin".into(),
                    path: "/root/docs/nested.bin".into(),
                    kind: FileKind::File,
                    size: 4096,
                    modified_unix: None,
                    permissions: None,
                }],
            );
            backend
                .files
                .insert("/root/docs/nested.bin".into(), expected_payload.clone());
            backend.fail_files.insert(
                "/root/broken.bin".into(),
                (vec![1u8; 512], "socket reset".into()),
            );

            let mgr = TransferManager::new(2);
            let dobj = build_remote_data_object(
                vec![
                    FileEntry {
                        name: "docs".into(),
                        path: "/root/docs".into(),
                        kind: FileKind::Directory,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    },
                    FileEntry {
                        name: "broken.bin".into(),
                        path: "/root/broken.bin".into(),
                        kind: FileKind::File,
                        size: 2048,
                        modified_unix: None,
                        permissions: None,
                    },
                ],
                Some(RemoteDragContext {
                    backend: Arc::new(backend),
                    transfer_manager: mgr.clone(),
                }),
            );

            unsafe {
                let async_cap: IDataObjectAsyncCapability =
                    dobj.cast().expect("IDataObjectAsyncCapability");
                async_cap.StartOperation(None).expect("StartOperation");
                let items = read_file_group_descriptor(&dobj).expect("stage 2 descriptors");
                let dir_idx = items.iter().position(|it| it.3 == "docs").unwrap() as i32;
                let nested_idx = items
                    .iter()
                    .position(|it| it.3 == r"docs\nested.bin")
                    .unwrap() as i32;
                let broken_idx = items
                    .iter()
                    .position(|it| it.3 == "broken.bin")
                    .unwrap() as i32;

                // Directory entry returns E_INVALIDARG for CFSTR_FILECONTENTS
                let dir_fmt = FORMATETC {
                    cfFormat: cf_file_contents(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: dir_idx,
                    tymed: TYMED_ISTREAM.0 as u32,
                };
                let dir_err = dobj
                    .GetData(&dir_fmt)
                    .err()
                    .expect("directory has no stream");
                assert_eq!(dir_err.code(), E_INVALIDARG);

                // Valid nested file streams all 4096 bytes and marks task Completed
                let file_fmt = FORMATETC {
                    cfFormat: cf_file_contents(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: nested_idx,
                    tymed: TYMED_ISTREAM.0 as u32,
                };
                let mut med = dobj.GetData(&file_fmt).expect("GetData file stream");
                assert_eq!(med.tymed, TYMED_ISTREAM.0 as u32);
                let stream: IStream = (*med.u.pstm).clone().expect("IStream present");
                let mut received = Vec::new();
                let mut chunk = [0u8; 700];
                loop {
                    let mut read_len = 0u32;
                    let hr = stream.Read(
                        chunk.as_mut_ptr() as *mut c_void,
                        chunk.len() as u32,
                        Some(&mut read_len),
                    );
                    hr.ok().expect("IStream::Read ok");
                    if read_len == 0 {
                        break;
                    }
                    received.extend_from_slice(&chunk[..read_len as usize]);
                }
                drop(stream);
                ReleaseStgMedium(&mut med);

                assert_eq!(received, expected_payload);
                let snap = mgr.snapshot();
                assert_eq!(snap.len(), 1);
                assert_eq!(snap[0].status, TransferStatus::Completed);
                assert!(!snap[0].can_pause_resume);

                // Failing backend propagates E_FAIL and marks task Failed(_)
                let fail_fmt = FORMATETC {
                    cfFormat: cf_file_contents(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: broken_idx,
                    tymed: TYMED_ISTREAM.0 as u32,
                };
                let mut fail_med = dobj.GetData(&fail_fmt).expect("GetData broken stream");
                let fail_stream: IStream = (*fail_med.u.pstm).clone().expect("IStream present");
                let mut fail_buf = [0u8; 4096];
                let mut err_hr = S_OK;
                for _ in 0..8 {
                    let mut n = 0u32;
                    let hr = fail_stream.Read(
                        fail_buf.as_mut_ptr() as *mut c_void,
                        fail_buf.len() as u32,
                        Some(&mut n),
                    );
                    if hr.is_err() {
                        err_hr = hr;
                        break;
                    }
                    if n == 0 {
                        break;
                    }
                }
                drop(fail_stream);
                ReleaseStgMedium(&mut fail_med);

                assert_eq!(err_hr, E_FAIL);
                let snap = mgr.snapshot();
                assert_eq!(snap.len(), 2);
                assert!(
                    matches!(snap[1].status, TransferStatus::Failed(ref msg) if msg.contains("socket reset")),
                    "expected Failed(socket reset), got {:?}",
                    snap[1].status
                );
            }
        });
    }

    #[test]
    fn test_remote_stream_stat_seek_copy_to_and_cancellation() {
        use windows::Win32::Foundation::ERROR_CANCELLED;
        use windows::Win32::System::Com::{
            CoTaskMemFree, DATADIR_GET, DATADIR_SET, STATFLAG_DEFAULT, STATFLAG_NONAME, STATSTG,
            STREAM_SEEK_CUR, STREAM_SEEK_SET, STGTY_STREAM,
        };
        use windows::Win32::System::Com::StructuredStorage::{
            CreateStreamOnHGlobal, GetHGlobalFromStream,
        };

        run_with_ole(|| {
            let payload: Vec<u8> = (0..1024).map(|i| (i % 199) as u8).collect();
            let mut backend = MockRemoteBackend::new();
            backend
                .files
                .insert("/root/data.bin".into(), payload.clone());

            let mgr = TransferManager::new(2);
            let dobj = build_remote_data_object(
                vec![FileEntry {
                    name: "data.bin".into(),
                    path: "/root/data.bin".into(),
                    kind: FileKind::File,
                    size: payload.len() as u64,
                    modified_unix: Some(1762336800),
                    permissions: None,
                }],
                Some(RemoteDragContext {
                    backend: Arc::new(backend),
                    transfer_manager: mgr.clone(),
                }),
            );

            unsafe {
                // EnumFormatEtc supports DATADIR_GET and rejects DATADIR_SET
                let enum_fmt = dobj.EnumFormatEtc(DATADIR_GET.0 as u32).expect("EnumFormatEtc(GET)");
                let mut fetched_fmt = [FORMATETC::default(); 8];
                let mut count = 0u32;
                let _ = enum_fmt.Next(&mut fetched_fmt, Some(&mut count));
                assert!(count >= 4);
                assert!(dobj.EnumFormatEtc(DATADIR_SET.0 as u32).is_err());

                let fmt = FORMATETC {
                    cfFormat: cf_file_contents(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: 0,
                    tymed: TYMED_ISTREAM.0 as u32,
                };

                // Stat + Seek + CopyTo
                let mut med = dobj.GetData(&fmt).expect("GetData stream");
                let stream: IStream = (*med.u.pstm).clone().expect("IStream present");

                let mut stat_noname = STATSTG::default();
                stream
                    .Stat(&mut stat_noname, STATFLAG_NONAME)
                    .expect("Stat(NONAME)");
                assert_eq!(stat_noname.r#type, STGTY_STREAM.0 as u32);
                assert_eq!(stat_noname.cbSize, payload.len() as u64);
                assert!(stat_noname.pwcsName.is_null());

                let mut stat_named = STATSTG::default();
                stream
                    .Stat(&mut stat_named, STATFLAG_DEFAULT)
                    .expect("Stat(DEFAULT)");
                assert!(!stat_named.pwcsName.is_null());
                let stat_name = stat_named.pwcsName.to_string().expect("UTF-16 name");
                assert_eq!(stat_name, "data.bin");
                CoTaskMemFree(Some(stat_named.pwcsName.0 as *const c_void));

                let mut pos = 99u64;
                stream
                    .Seek(0, STREAM_SEEK_SET, Some(&mut pos))
                    .expect("Seek(0, SET) at offset 0");
                assert_eq!(pos, 0);

                let dst_mem_stream =
                    CreateStreamOnHGlobal(HGLOBAL::default(), true).expect("CreateStreamOnHGlobal");
                let mut copied_read = 0u64;
                let mut copied_written = 0u64;
                stream
                    .CopyTo(
                        &dst_mem_stream,
                        u64::MAX,
                        Some(&mut copied_read),
                        Some(&mut copied_written),
                    )
                    .expect("CopyTo");
                assert_eq!(copied_read, payload.len() as u64);
                assert_eq!(copied_written, payload.len() as u64);

                let dst_hglobal = GetHGlobalFromStream(&dst_mem_stream).expect("GetHGlobalFromStream");
                let dst_ptr = GlobalLock(dst_hglobal) as *const u8;
                assert!(!dst_ptr.is_null());
                let dst_slice = std::slice::from_raw_parts(dst_ptr, payload.len());
                assert_eq!(dst_slice, payload.as_slice());
                let _ = GlobalUnlock(dst_hglobal);

                let mut cur_pos = 0u64;
                stream
                    .Seek(0, STREAM_SEEK_CUR, Some(&mut cur_pos))
                    .expect("Seek(0, CUR)");
                assert_eq!(cur_pos, payload.len() as u64);

                drop(stream);
                ReleaseStgMedium(&mut med);
                assert_eq!(mgr.snapshot()[0].status, TransferStatus::Completed);

                // Early drop after partial read cancels the tracked transfer
                let mut med2 = dobj.GetData(&fmt).expect("GetData stream 2");
                let stream2: IStream = (*med2.u.pstm).clone().expect("IStream 2");
                let mut head = [0u8; 64];
                let mut head_read = 0u32;
                stream2
                    .Read(head.as_mut_ptr() as *mut c_void, 64, Some(&mut head_read))
                    .ok()
                    .expect("partial Read ok");
                assert_eq!(head_read, 64);
                drop(stream2);
                ReleaseStgMedium(&mut med2);
                assert_eq!(mgr.snapshot()[1].status, TransferStatus::Cancelled);

                // External drawer cancel returns ERROR_CANCELLED HRESULT on next Read
                let mut med3 = dobj.GetData(&fmt).expect("GetData stream 3");
                let stream3: IStream = (*med3.u.pstm).clone().expect("IStream 3");
                let mut head3 = [0u8; 32];
                let mut n3 = 0u32;
                stream3
                    .Read(head3.as_mut_ptr() as *mut c_void, 32, Some(&mut n3))
                    .ok()
                    .expect("initial Read 3 ok");
                let cancel_id = mgr.snapshot()[2].id;
                mgr.cancel(cancel_id);
                let mut rest3 = [0u8; 64];
                let mut n3_rest = 0u32;
                let cancel_hr =
                    stream3.Read(rest3.as_mut_ptr() as *mut c_void, 64, Some(&mut n3_rest));
                assert_eq!(cancel_hr, HRESULT::from_win32(ERROR_CANCELLED.0));
                drop(stream3);
                ReleaseStgMedium(&mut med3);

                // Attach drag image fallback onto RemoteFileDataObject
                attach_system_drag_image(
                    HWND::default(),
                    POINT { x: 8, y: 8 },
                    &dobj,
                    0,
                    0,
                    "data.bin",
                    2,
                    0,
                );
            }
        });
    }

    #[test]
    fn test_remote_stream_stopping_at_stat_cb_size_marks_completed_and_buffers_growth() {
        use windows::Win32::System::Com::StructuredStorage::{
            CreateStreamOnHGlobal, GetHGlobalFromStream,
        };
        use windows::Win32::System::Com::{STATFLAG_NONAME, STATSTG};

        run_with_ole(|| {
            let exact_payload: Vec<u8> = (0..4096).map(|i| (i % 233) as u8).collect();
            let grown_payload = b"0123456789ABCDE".to_vec();
            let mut backend = MockRemoteBackend::new();
            backend
                .files
                .insert("/root/exact.bin".into(), exact_payload.clone());
            backend.files.insert("/root/empty.bin".into(), Vec::new());
            backend
                .files
                .insert("/root/grown.bin".into(), grown_payload.clone());
            backend.fail_files.insert(
                "/root/tail_fail.bin".into(),
                (vec![0x5Au8; 512], "tail check failed".into()),
            );

            let mgr = TransferManager::new(2);
            let dobj = build_remote_data_object(
                vec![
                    FileEntry {
                        name: "exact.bin".into(),
                        path: "/root/exact.bin".into(),
                        kind: FileKind::File,
                        size: exact_payload.len() as u64,
                        modified_unix: None,
                        permissions: None,
                    },
                    FileEntry {
                        name: "empty.bin".into(),
                        path: "/root/empty.bin".into(),
                        kind: FileKind::File,
                        size: 0,
                        modified_unix: None,
                        permissions: None,
                    },
                    FileEntry {
                        name: "grown.bin".into(),
                        path: "/root/grown.bin".into(),
                        kind: FileKind::File,
                        size: 10, // Metadata lags behind actual 15-byte server payload
                        modified_unix: None,
                        permissions: None,
                    },
                    FileEntry {
                        name: "tail_fail.bin".into(),
                        path: "/root/tail_fail.bin".into(),
                        kind: FileKind::File,
                        size: 512,
                        modified_unix: None,
                        permissions: None,
                    },
                ],
                Some(RemoteDragContext {
                    backend: Arc::new(backend),
                    transfer_manager: mgr.clone(),
                }),
            );

            unsafe {
                // 1. Read exact stat.cbSize (4096) bytes without trailing 0-byte Read, then drop immediately
                let fmt0 = FORMATETC {
                    cfFormat: cf_file_contents(),
                    ptd: null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: 0,
                    tymed: TYMED_ISTREAM.0 as u32,
                };
                let mut med0 = dobj.GetData(&fmt0).expect("GetData exact.bin");
                let stream0: IStream = (*med0.u.pstm).clone().expect("IStream 0");
                let mut stat0 = STATSTG::default();
                stream0.Stat(&mut stat0, STATFLAG_NONAME).expect("Stat 0");
                assert_eq!(stat0.cbSize, 4096);

                let mut buf0 = vec![0u8; stat0.cbSize as usize];
                let mut read0 = 0u32;
                stream0
                    .Read(
                        buf0.as_mut_ptr() as *mut c_void,
                        stat0.cbSize as u32,
                        Some(&mut read0),
                    )
                    .ok()
                    .expect("Read exact stat.cbSize");
                assert_eq!(read0, 4096);
                assert_eq!(buf0, exact_payload);
                drop(stream0);
                ReleaseStgMedium(&mut med0);
                assert_eq!(
                    mgr.snapshot()[0].status,
                    TransferStatus::Completed,
                    "stopping right at STATSTG.cbSize must finalize as Completed"
                );

                // 2. CopyTo(&dst, stat.cbSize) on exact.bin and empty.bin (cbSize == 0)
                let mut med0_copy = dobj.GetData(&fmt0).expect("GetData exact.bin copy");
                let stream0_copy: IStream = (*med0_copy.u.pstm).clone().expect("IStream 0 copy");
                let dst0 = CreateStreamOnHGlobal(HGLOBAL::default(), true).unwrap();
                stream0_copy
                    .CopyTo(&dst0, 4096, None, None)
                    .expect("CopyTo exact cbSize");
                let hg0 = GetHGlobalFromStream(&dst0).unwrap();
                let ptr0 = GlobalLock(hg0) as *const u8;
                assert_eq!(
                    std::slice::from_raw_parts(ptr0, 4096),
                    exact_payload.as_slice()
                );
                let _ = GlobalUnlock(hg0);
                drop(stream0_copy);
                ReleaseStgMedium(&mut med0_copy);
                assert_eq!(mgr.snapshot()[1].status, TransferStatus::Completed);

                let fmt1 = FORMATETC { lindex: 1, ..fmt0 };
                let mut med1 = dobj.GetData(&fmt1).expect("GetData empty.bin");
                let stream1: IStream = (*med1.u.pstm).clone().expect("IStream 1");
                let dst1 = CreateStreamOnHGlobal(HGLOBAL::default(), true).unwrap();
                stream1.CopyTo(&dst1, 0, None, None).expect("CopyTo 0 bytes");
                drop(stream1);
                ReleaseStgMedium(&mut med1);
                assert_eq!(mgr.snapshot()[2].status, TransferStatus::Completed);

                // 3. File grew beyond entry.size: lookahead byte is preserved cleanly across Read calls
                let fmt2 = FORMATETC { lindex: 2, ..fmt0 };
                let mut med2 = dobj.GetData(&fmt2).expect("GetData grown.bin");
                let stream2: IStream = (*med2.u.pstm).clone().expect("IStream 2");
                let mut first_part = [0u8; 10];
                let mut n_first = 0u32;
                stream2
                    .Read(first_part.as_mut_ptr() as *mut c_void, 10, Some(&mut n_first))
                    .ok()
                    .expect("first Read 10 bytes");
                assert_eq!(n_first, 10);
                assert_eq!(&first_part, b"0123456789");

                let mut second_part = [0u8; 16];
                let mut n_second = 0u32;
                stream2
                    .Read(
                        second_part.as_mut_ptr() as *mut c_void,
                        16,
                        Some(&mut n_second),
                    )
                    .ok()
                    .expect("second Read delivers lookahead + remainder");
                assert_eq!(n_second, 5);
                assert_eq!(&second_part[..5], b"ABCDE");
                drop(stream2);
                ReleaseStgMedium(&mut med2);
                assert_eq!(mgr.snapshot()[3].status, TransferStatus::Completed);

                // 4. Backend error right after declared size propagates E_FAIL instead of false Completed
                let fmt3 = FORMATETC { lindex: 3, ..fmt0 };
                let mut med3 = dobj.GetData(&fmt3).expect("GetData tail_fail.bin");
                let stream3: IStream = (*med3.u.pstm).clone().expect("IStream 3");
                let mut buf3 = [0u8; 512];
                let mut n3 = 0u32;
                let hr3 = stream3.Read(buf3.as_mut_ptr() as *mut c_void, 512, Some(&mut n3));
                assert_eq!(hr3, E_FAIL);
                drop(stream3);
                ReleaseStgMedium(&mut med3);
                assert!(
                    matches!(mgr.snapshot()[4].status, TransferStatus::Failed(ref msg) if msg.contains("tail check failed")),
                    "expected Failed(tail check failed), got {:?}",
                    mgr.snapshot()[4].status
                );
            }
        });
    }

    #[test]
    fn test_fallback_drag_bitmap_flushes_gdi_and_preserves_opaque_alpha() {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
        use windows::Win32::UI::Shell::{
            SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
            SHGetFileInfoW,
        };

        run_with_ole(|| unsafe {
            let mut sfi = SHFILEINFOW::default();
            let sys_list = SHGetFileInfoW(
                w!("report.txt"),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut sfi),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            ) as isize;
            let (hbmp, bits, width, height) =
                build_fallback_drag_bitmap(sys_list, sfi.iIcon, "report.pdf", 2, 0)
                    .expect("build_fallback_drag_bitmap");

            let slice = std::slice::from_raw_parts(bits as *const u32, (width * height) as usize);
            let mut opaque_count = 0usize;
            let mut non_bg_text_pixels = 0usize;
            let mut non_bg_icon_pixels = 0usize;
            for y in 1..(height - 1) {
                for x in 1..(width - 1) {
                    let px = slice[(y * width + x) as usize];
                    assert_eq!(
                        px & 0xFF00_0000,
                        0xFF00_0000,
                        "every DIB pixel at ({x},{y}) must retain opaque 0xFF alpha after GdiFlush"
                    );
                    opaque_count += 1;
                    let rgb = px & 0x00FF_FFFF;
                    if rgb != 0x00F4_F6FA && rgb != 0x00CB_D5E1 {
                        if x >= 28 {
                            non_bg_text_pixels += 1;
                        } else {
                            non_bg_icon_pixels += 1;
                        }
                    }
                }
            }

            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            assert!(opaque_count > 0);
            assert!(
                non_bg_text_pixels > 10,
                "expected flushed opaque glyph pixels in text area, got {non_bg_text_pixels}"
            );
            assert!(
                sys_list == 0 || non_bg_icon_pixels > 5,
                "expected opaque icon pixels when system image list is available, got {non_bg_icon_pixels}"
            );
        });
    }

    #[test]
    fn test_local_shell_data_object_exposes_cf_hdrop_and_local_source_marker() {
        run_with_ole(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let file_path = dir.path().join("hello_dnd.txt");
            std::fs::write(&file_path, b"rustduck local shell payload").expect("write temp file");

            let parent_str = dir.path().to_string_lossy().to_string();
            let file_str = file_path.to_string_lossy().to_string();

            let dobj = unsafe {
                build_local_shell_data_object(&parent_str, std::slice::from_ref(&file_str))
                    .expect("build_local_shell_data_object")
            };

            assert_eq!(read_source_pane_marker(&dobj), Some(true));
            let hdrop_paths = read_hdrop_paths_from_data_object(&dobj);
            assert_eq!(hdrop_paths.len(), 1);
            assert!(
                hdrop_paths[0].eq_ignore_ascii_case(&file_str),
                "expected {:?}, got {:?}",
                file_str,
                hdrop_paths[0]
            );

            // Also verify attach_system_drag_image fallback runs cleanly without panicking or leaking
            unsafe {
                attach_system_drag_image(
                    HWND::default(),
                    POINT { x: 10, y: 10 },
                    &dobj,
                    0,
                    0,
                    "hello_dnd.txt",
                    1,
                    0,
                );
            }
        });
    }

    #[test]
    fn test_attach_system_drag_image_starts_with_external_drop_text_disabled_and_clr_none() {
        use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
        use windows::Win32::UI::Shell::DSH_ALLOWDROPDESCRIPTIONTEXT;

        // DragImageBits uses a fixed 24-byte WOW64-compatible wire header (6 x u32:
        // cx, cy, ptOffset.x, ptOffset.y, truncated hbmp, crColorKey) followed by cx*cy*4 ARGB pixels.
        const DRAG_IMAGE_BITS_WIRE_HEADER_LEN: usize = 24;

        unsafe fn read_u32_format(dobj: &IDataObject, cf: u16) -> Option<u32> {
            let bytes = unsafe { read_hglobal_bytes(dobj, cf)? };
            if bytes.len() < 4 {
                return None;
            }
            Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }

        run_with_ole(|| unsafe {
            let dir = tempfile::tempdir().expect("tempdir");
            let file_path = dir.path().join("local_item.txt");
            std::fs::write(&file_path, b"payload").expect("write temp file");
            let parent_str = dir.path().to_string_lossy().to_string();
            let file_str = file_path.to_string_lossy().to_string();

            let local_dobj =
                build_local_shell_data_object(&parent_str, std::slice::from_ref(&file_str))
                    .expect("build_local_shell_data_object");
            attach_system_drag_image(
                HWND::default(),
                POINT { x: 12, y: 12 },
                &local_dobj,
                0,
                0,
                "local_item.txt",
                1,
                0,
            );

            let remote_dobj = build_remote_data_object(
                vec![FileEntry {
                    name: "remote_item.txt".into(),
                    path: "/srv/remote_item.txt".into(),
                    kind: FileKind::File,
                    size: 128,
                    modified_unix: None,
                    permissions: None,
                }],
                None,
            );
            attach_system_drag_image(
                HWND::default(),
                POINT { x: 12, y: 12 },
                &remote_dobj,
                0,
                0,
                "remote_item.txt",
                1,
                0,
            );

            let cf_bits = RegisterClipboardFormatW(w!("DragImageBits")) as u16;
            assert_ne!(cf_bits, 0);

            for (label, dobj) in [("local", &local_dobj), ("remote", &remote_dobj)] {
                let dsh_flags =
                    read_u32_format(dobj, cf_drag_source_helper_flags()).unwrap_or(0);
                assert_eq!(
                    dsh_flags & (DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32),
                    0,
                    "{label}: attach_system_drag_image must not pre-enable DSH_ALLOWDROPDESCRIPTIONTEXT for external Explorer targets"
                );

                let bits = read_hglobal_bytes(dobj, cf_bits)
                    .unwrap_or_else(|| panic!("{label}: DragImageBits must be populated"));
                assert!(
                    bits.len() > DRAG_IMAGE_BITS_WIRE_HEADER_LEN,
                    "{label}: DragImageBits header too small ({})",
                    bits.len()
                );
                let cx = i32::from_le_bytes([bits[0], bits[1], bits[2], bits[3]]);
                let cy = i32::from_le_bytes([bits[4], bits[5], bits[6], bits[7]]);
                let cr_color_key = u32::from_le_bytes([bits[20], bits[21], bits[22], bits[23]]);
                assert_eq!(
                    bits.len(),
                    DRAG_IMAGE_BITS_WIRE_HEADER_LEN + (cx as usize) * (cy as usize) * 4,
                    "{label}: DragImageBits payload size must equal 24-byte header + cx*cy*4 pixels"
                );
                assert_eq!(
                    cr_color_key,
                    0xFFFF_FFFF,
                    "{label}: fallback 32-bpp ARGB drag bitmap must pass CLR_NONE (0xFFFFFFFF) color key"
                );
            }
        });
    }
}
