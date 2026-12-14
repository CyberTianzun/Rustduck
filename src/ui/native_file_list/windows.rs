use super::windows_dnd::{
    PaneDropTarget, attach_system_drag_image, build_local_shell_data_object,
    build_remote_data_object,
};
use super::{
    CopyUrlMenuEntry, CopyUrlMenuSpec, NativeContextMenuAction, NativeEventSink, NativePaneEvent,
    NativePaneSnapshot, NativeRowViewModel, RemoteDragContext, build_copy_url_menu_spec,
    map_row_index_to_entry, resolve_inline_rename_entry, resolve_selected_entries,
    should_commit_inline_rename,
};
use crate::i18n::i18n;
use crate::models::{FileEntry, ProtocolKind};
use crate::storage::RemoteUrlKind;
use crate::ui::file_pane::SortColumn;
use futures::channel::mpsc::UnboundedReceiver;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, CreateSolidBrush, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FillRect, HFONT, HGDIOBJ, InvalidateRect,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Ole::{
    DROPEFFECT_COPY, IDropSource, IDropTarget, OleInitialize, OleUninitialize, RegisterDragDrop,
    RevokeDragDrop,
};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, CDRF_NOTIFYPOSTPAINT,
    CDRF_SKIPDEFAULT, HDF_LEFT, HDF_RIGHT, HDF_SORTDOWN, HDF_SORTUP, HDF_STRING, HDI_FORMAT,
    HDITEMW, HDM_GETITEMW, HDM_SETITEMW, HEADER_CONTROL_FORMAT_FLAGS, ICC_LISTVIEW_CLASSES,
    INITCOMMONCONTROLSEX, InitCommonControlsEx, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT,
    LVCFMT_RIGHT, LVCOLUMNW, LVIF_IMAGE, LVIF_STATE, LVIF_TEXT, LVIS_SELECTED, LVITEMW,
    LVM_EDITLABELW, LVM_ENSUREVISIBLE, LVM_GETHEADER, LVM_GETITEMSTATE, LVM_GETNEXTITEM,
    LVM_INSERTCOLUMNW, LVM_REDRAWITEMS, LVM_SETBKCOLOR, LVM_SETCOLUMNW, LVM_SETCOLUMNWIDTH,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETIMAGELIST, LVM_SETITEMCOUNT, LVM_SETITEMSTATE,
    LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR, LVN_BEGINDRAG, LVN_BEGINLABELEDITW, LVN_COLUMNCLICK,
    LVN_ENDLABELEDITW, LVN_GETDISPINFOW, LVN_ITEMCHANGED, LVN_KEYDOWN, LVN_ODSTATECHANGED,
    LVNI_FOCUSED, LVNI_SELECTED, LVS_EDITLABELS, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT,
    LVS_EX_HEADERDRAGDROP, LVS_OWNERDATA, LVS_REPORT, LVS_SHAREIMAGELISTS, LVS_SHOWSELALWAYS,
    LVSICF_NOINVALIDATEALL, LVSICF_NOSCROLL, LVSIL_SMALL, NM_CUSTOMDRAW, NM_DBLCLK, NM_RCLICK,
    NMCUSTOMDRAW, NMHDR, NMITEMACTIVATE, NMLISTVIEW, NMLVDISPINFOW, NMLVKEYDOWN, SetWindowTheme,
    WC_LISTVIEWW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetFocus, VK_A, VK_BACK, VK_CONTROL, VK_DELETE, VK_ESCAPE,
    VK_F2, VK_RETURN,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DefSubclassProc, ILFindLastID, ILFree, IShellFolder, RemoveWindowSubclass, SHBindToObject,
    SHBindToParent, SHDoDragDrop, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX,
    SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHParseDisplayName, SetWindowSubclass,
};
#[cfg(test)]
use windows::Win32::UI::WindowsAndMessaging::{
    GetMenuItemCount, GetMenuState, GetSubMenu, MF_BYPOSITION, WS_POPUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow, GWL_STYLE,
    GetClientRect, GetCursorPos, GetWindowLongW, HMENU, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, NONCLIENTMETRICSW, PostMessageW, SPI_GETNONCLIENTMETRICS, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowLongW, SetWindowPos, ShowWindow, SystemParametersInfoW, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CONTEXTMENU,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_NOTIFY, WM_NULL, WM_RBUTTONDOWN, WM_SETFONT, WS_CHILD,
    WS_CLIPCHILDREN, WS_TABSTOP,
};
use windows::core::{PCWSTR, PWSTR, w};

const PARENT_SUBCLASS_ID: usize = 0x5244_0001;
const CHILD_SUBCLASS_ID: usize = 0x5244_0002;
const LEFT_LISTVIEW_ID: usize = 1001;
const RIGHT_LISTVIEW_ID: usize = 1002;
const WM_APP_SHOW_CONTEXT_MENU: u32 = WM_APP + 0x42;

const CMD_TRANSFER: u32 = 30_001;
const CMD_OPEN: u32 = 30_002;
const CMD_RENAME: u32 = 30_003;
const CMD_NEW_FOLDER: u32 = 30_004;
const CMD_DELETE: u32 = 30_005;
const CMD_COPY_PATH: u32 = 30_006;
const CMD_REFRESH: u32 = 30_007;
const CMD_REVEAL_IN_SHELL: u32 = 30_008;
const CMD_COPY_URL_BASE: u32 = 30_100;

#[inline]
unsafe fn send_msg(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> LRESULT {
    unsafe { SendMessageW(hwnd, msg, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }
}

pub fn can_use_shell_context_menu(current_path: &str, selected_paths: &[String]) -> bool {
    let trimmed = current_path.trim();
    if trimmed.is_empty() || trimmed == "/" || trimmed == "\\" {
        return false;
    }
    !selected_paths.is_empty()
}

pub fn resolve_drag_source_paths(
    selected_paths: &[String],
    dragged_row: i32,
    has_parent: bool,
    entries: &[FileEntry],
) -> Vec<String> {
    if dragged_row >= 0 {
        match map_row_index_to_entry(dragged_row as usize, has_parent, entries) {
            Some(Ok(entry)) => {
                if matches!(entry.kind, crate::models::FileKind::Bucket) {
                    return Vec::new();
                }
                if selected_paths.iter().any(|p| p == &entry.path) {
                    return selected_paths.to_vec();
                }
                return vec![entry.path.clone()];
            }
            _ => return Vec::new(),
        }
    }
    selected_paths.to_vec()
}

pub struct ShellIconCache {
    sys_image_list: isize,
    folder_icon: i32,
    drive_icon: i32,
    default_file_icon: i32,
    by_ext: HashMap<String, i32>,
}

impl ShellIconCache {
    pub fn new() -> Self {
        let mut sfi = SHFILEINFOW::default();
        let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES;
        let sys_list = unsafe {
            SHGetFileInfoW(
                w!("C:\\"),
                FILE_ATTRIBUTE_DIRECTORY,
                Some(&mut sfi),
                size_of::<SHFILEINFOW>() as u32,
                flags,
            )
        };
        let drive_icon = sfi.iIcon;

        let mut dir_sfi = SHFILEINFOW::default();
        unsafe {
            SHGetFileInfoW(
                w!("folder"),
                FILE_ATTRIBUTE_DIRECTORY,
                Some(&mut dir_sfi),
                size_of::<SHFILEINFOW>() as u32,
                flags,
            );
        }
        let folder_icon = dir_sfi.iIcon;

        let mut file_sfi = SHFILEINFOW::default();
        unsafe {
            SHGetFileInfoW(
                w!("file.bin"),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut file_sfi),
                size_of::<SHFILEINFOW>() as u32,
                flags,
            );
        }
        let default_file_icon = file_sfi.iIcon;

        Self {
            sys_image_list: sys_list as isize,
            folder_icon,
            drive_icon,
            default_file_icon,
            by_ext: HashMap::new(),
        }
    }

    pub fn icon_index_for(
        &mut self,
        is_dir: bool,
        is_drive_or_bucket: bool,
        is_parent_row: bool,
        ext: &str,
    ) -> i32 {
        if is_parent_row || (is_dir && !is_drive_or_bucket) {
            return self.folder_icon;
        }
        if is_drive_or_bucket {
            return self.drive_icon;
        }
        let key = ext.trim().to_ascii_lowercase();
        if key.is_empty() {
            return self.default_file_icon;
        }
        if let Some(&cached) = self.by_ext.get(&key) {
            return cached;
        }

        let dummy_name: Vec<u16> = format!("dummy.{key}\0").encode_utf16().collect();
        let mut sfi = SHFILEINFOW::default();
        let res = unsafe {
            SHGetFileInfoW(
                PCWSTR(dummy_name.as_ptr()),
                FILE_ATTRIBUTE_NORMAL,
                Some(&mut sfi),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            )
        };
        let idx = if res != 0 {
            sfi.iIcon
        } else {
            self.default_file_icon
        };
        self.by_ext.insert(key, idx);
        idx
    }
}

pub(super) struct PaneControlState {
    hwnd: isize,
    visible: bool,
    bounds_px: (i32, i32, i32, i32),
    is_dark: Option<bool>,
    tab_idx: usize,
    entries_revision: u64,
    pub(super) remote_protocol: Option<ProtocolKind>,
    remote_drag_ctx: Option<RemoteDragContext>,
    pub(super) current_path: String,
    pub(super) has_parent: bool,
    sort_col: SortColumn,
    sort_ascending: bool,
    header_labels: (String, String, String),
    rows: Arc<Vec<NativeRowViewModel>>,
    pub(super) entries: Arc<Vec<FileEntry>>,
    selected_paths: Vec<String>,
    editing_original_path: Option<String>,
}

impl PaneControlState {
    fn new() -> Self {
        Self {
            hwnd: 0,
            visible: false,
            bounds_px: (0, 0, 0, 0),
            is_dark: None,
            tab_idx: usize::MAX,
            entries_revision: u64::MAX,
            remote_protocol: None,
            remote_drag_ctx: None,
            current_path: String::new(),
            has_parent: false,
            sort_col: SortColumn::Name,
            sort_ascending: true,
            header_labels: (String::new(), String::new(), String::new()),
            rows: Arc::new(Vec::new()),
            entries: Arc::new(Vec::new()),
            selected_paths: Vec::new(),
            editing_original_path: None,
        }
    }

    fn take_hide_hwnd(&mut self) -> Option<HWND> {
        if self.visible && self.hwnd != 0 {
            self.visible = false;
            Some(HWND(self.hwnd as *mut c_void))
        } else {
            None
        }
    }
}

pub(super) struct HostInner {
    parent_hwnd: isize,
    subclass_ctx_ptr: usize,
    ui_font: isize,
    icon_cache: ShellIconCache,
    pub(super) left: PaneControlState,
    pub(super) right: PaneControlState,
    pub(super) events: NativeEventSink,
}

pub struct PlatformHost {
    state: Arc<Mutex<HostInner>>,
    suppress_selection_events: Arc<AtomicBool>,
    in_context_menu: Arc<AtomicBool>,
    in_drag_loop: Arc<AtomicBool>,
    ole_initialized: bool,
}

impl Default for PlatformHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PlatformHost {
    fn drop(&mut self) {
        self.teardown();
        if self.ole_initialized {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

impl PlatformHost {
    pub fn new() -> Self {
        let ole_initialized = unsafe {
            let ole_ok = OleInitialize(None).is_ok();
            let icc = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            };
            let _ = InitCommonControlsEx(&icc);
            ole_ok
        };

        let inner = HostInner {
            parent_hwnd: 0,
            subclass_ctx_ptr: 0,
            ui_font: create_message_font(),
            icon_cache: ShellIconCache::new(),
            left: PaneControlState::new(),
            right: PaneControlState::new(),
            events: NativeEventSink::default(),
        };

        Self {
            state: Arc::new(Mutex::new(inner)),
            suppress_selection_events: Arc::new(AtomicBool::new(false)),
            in_context_menu: Arc::new(AtomicBool::new(false)),
            in_drag_loop: Arc::new(AtomicBool::new(false)),
            ole_initialized,
        }
    }

    pub fn sync_pane(&self, window: &gpui_kit::Window, snapshot: &NativePaneSnapshot) {
        let Ok(raw_handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(win32_handle) = raw_handle.as_raw() else {
            return;
        };
        let parent_hwnd_val = win32_handle.hwnd.get();
        if parent_hwnd_val == 0 {
            return;
        }
        self.sync_pane_for_parent_hwnd(parent_hwnd_val, snapshot);
    }

    pub(crate) fn sync_pane_for_parent_hwnd(
        &self,
        parent_hwnd_val: isize,
        snapshot: &NativePaneSnapshot,
    ) {
        if self.in_context_menu.load(Ordering::SeqCst)
            || self.in_drag_loop.load(Ordering::SeqCst)
        {
            return;
        }
        self.ensure_controls_created(parent_hwnd_val);

        let mut guard = self.state.lock().unwrap();
        let sys_img_list = guard.icon_cache.sys_image_list;
        for row in snapshot.rows.iter() {
            let is_drive_or_bucket = row.is_bucket || (row.is_dir && row.name.ends_with(':'));
            let _ = guard.icon_cache.icon_index_for(
                row.is_dir,
                is_drive_or_bucket,
                row.is_parent_row,
                &row.extension,
            );
        }

        let pane = if snapshot.is_local {
            &mut guard.left
        } else {
            &mut guard.right
        };
        let hwnd = HWND(pane.hwnd as *mut c_void);
        if hwnd.0.is_null() {
            return;
        }

        let need_imagelist = if pane.is_dark.is_none() && sys_img_list != 0 {
            Some(sys_img_list)
        } else {
            None
        };

        let bounds_changed = pane.bounds_px != snapshot.bounds_px;
        let vis_changed = pane.visible != snapshot.visible;
        pane.bounds_px = snapshot.bounds_px;
        pane.visible = snapshot.visible;

        if !snapshot.visible {
            drop(guard);
            if vis_changed {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    if parent_hwnd_val != 0 {
                        let _ = SetFocus(Some(HWND(parent_hwnd_val as *mut c_void)));
                    }
                }
            }
            return;
        }

        let need_theme = if pane.is_dark != Some(snapshot.is_dark) {
            pane.is_dark = Some(snapshot.is_dark);
            Some(snapshot.is_dark)
        } else {
            None
        };

        let t = i18n();
        let desired_labels = (
            t.col_name().to_string(),
            t.col_modified().to_string(),
            t.col_size().to_string(),
        );
        let sort_changed =
            pane.sort_col != snapshot.sort_col || pane.sort_ascending != snapshot.sort_ascending;
        let need_headers = if pane.header_labels != desired_labels || sort_changed {
            pane.header_labels = desired_labels.clone();
            pane.sort_col = snapshot.sort_col;
            pane.sort_ascending = snapshot.sort_ascending;
            Some((desired_labels, snapshot.sort_col, snapshot.sort_ascending))
        } else {
            None
        };

        let data_changed = pane.tab_idx != snapshot.tab_idx
            || pane.entries_revision != snapshot.entries_revision
            || pane.rows.len() != snapshot.rows.len();
        pane.tab_idx = snapshot.tab_idx;
        pane.entries_revision = snapshot.entries_revision;
        pane.remote_protocol = if snapshot.is_local {
            None
        } else {
            snapshot.remote_protocol
        };
        pane.remote_drag_ctx = if snapshot.is_local {
            None
        } else {
            snapshot.remote_drag_ctx.clone()
        };
        pane.current_path = snapshot.current_path.clone();
        pane.has_parent = snapshot.has_parent;
        pane.rows = Arc::clone(&snapshot.rows);
        pane.entries = Arc::clone(&snapshot.entries);

        let item_count = data_changed.then_some(pane.rows.len());
        let need_sel_sync = if data_changed || pane.selected_paths != snapshot.selected_paths {
            pane.selected_paths = snapshot.selected_paths.clone();
            Some(Arc::clone(&pane.rows))
        } else {
            None
        };
        let (x, y, w, h) = snapshot.bounds_px;
        drop(guard);

        if let Some(img_list) = need_imagelist {
            unsafe {
                send_msg(hwnd, LVM_SETIMAGELIST, LVSIL_SMALL as usize, img_list);
            }
        }
        if bounds_changed {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    w.max(1),
                    h.max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            resize_columns_to_width(hwnd, w);
        }
        if vis_changed {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        if let Some(is_dark) = need_theme {
            apply_listview_theme(hwnd, is_dark);
        }
        if let Some((labels, sort_col, sort_asc)) = need_headers {
            update_column_headers_and_sort(hwnd, &labels, sort_col, sort_asc);
        }
        if let Some(count) = item_count {
            unsafe {
                send_msg(
                    hwnd,
                    LVM_SETITEMCOUNT,
                    count,
                    (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
                );
                if count > 0 {
                    send_msg(hwnd, LVM_REDRAWITEMS, 0, (count - 1) as isize);
                }
            }
        }
        if let Some(rows_clone) = need_sel_sync {
            let sel_set: HashSet<&str> =
                snapshot.selected_paths.iter().map(|s| s.as_str()).collect();
            self.suppress_selection_events.store(true, Ordering::SeqCst);
            sync_listview_selection(hwnd, &rows_clone, &sel_set);
            self.suppress_selection_events
                .store(false, Ordering::SeqCst);
        }
    }

    pub fn hide_all(&self) {
        let (left_hwnd, right_hwnd, parent_hwnd_val) = {
            let mut guard = self.state.lock().unwrap();
            (
                guard.left.take_hide_hwnd(),
                guard.right.take_hide_hwnd(),
                guard.parent_hwnd,
            )
        };
        let any_hidden = left_hwnd.is_some() || right_hwnd.is_some();
        unsafe {
            for hwnd in [left_hwnd, right_hwnd].into_iter().flatten() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            if any_hidden && parent_hwnd_val != 0 {
                let _ = SetFocus(Some(HWND(parent_hwnd_val as *mut c_void)));
            }
        }
    }

    pub fn teardown(&self) {
        let (left_hwnd, right_hwnd, parent_hwnd, subclass_ctx_ptr) = {
            let mut guard = self.state.lock().unwrap();
            let tup = (
                guard.left.hwnd,
                guard.right.hwnd,
                guard.parent_hwnd,
                guard.subclass_ctx_ptr,
            );
            guard.left.hwnd = 0;
            guard.right.hwnd = 0;
            guard.left.visible = false;
            guard.right.visible = false;
            guard.left.remote_drag_ctx = None;
            guard.right.remote_drag_ctx = None;
            guard.parent_hwnd = 0;
            guard.subclass_ctx_ptr = 0;
            guard.events.close();
            tup
        };
        unsafe {
            teardown_win32_controls(left_hwnd, right_hwnd, parent_hwnd, subclass_ctx_ptr);
        }
    }

    pub fn drain_events(&self) -> Vec<NativePaneEvent> {
        let mut guard = self.state.lock().unwrap();
        guard.events.drain()
    }

    pub fn subscribe_wakeup(&self) -> UnboundedReceiver<()> {
        let mut guard = self.state.lock().unwrap();
        guard.events.subscribe()
    }

    pub fn push_event(&self, event: NativePaneEvent) {
        let mut guard = self.state.lock().unwrap();
        guard.events.push(event);
    }

    fn ensure_controls_created(&self, parent_hwnd_val: isize) {
        let (old_left, old_right, old_parent, old_ctx, font_val) = {
            let mut guard = self.state.lock().unwrap();
            if guard.parent_hwnd == parent_hwnd_val && guard.left.hwnd != 0 && guard.right.hwnd != 0
            {
                return;
            }
            let tup = (
                guard.left.hwnd,
                guard.right.hwnd,
                guard.parent_hwnd,
                guard.subclass_ctx_ptr,
                guard.ui_font,
            );
            guard.left.hwnd = 0;
            guard.right.hwnd = 0;
            guard.parent_hwnd = 0;
            guard.subclass_ctx_ptr = 0;
            tup
        };

        unsafe {
            teardown_win32_controls(old_left, old_right, old_parent, old_ctx);
        }

        let parent_hwnd = HWND(parent_hwnd_val as *mut c_void);
        unsafe {
            let style = GetWindowLongW(parent_hwnd, GWL_STYLE) as u32;
            if (style & WS_CLIPCHILDREN.0) == 0 {
                SetWindowLongW(parent_hwnd, GWL_STYLE, (style | WS_CLIPCHILDREN.0) as i32);
            }
            // Revoke GPUI's default OLE IDropTarget on parent_hwnd so the native child
            // SysListView32 PaneDropTargets handle OLE drag-and-drop directly.
            let _ = RevokeDragDrop(parent_hwnd);
        }

        let ctx_ptr = Box::into_raw(Box::new(SubclassContext {
            state: Arc::downgrade(&self.state),
            suppress_selection: Arc::clone(&self.suppress_selection_events),
            in_context_menu: Arc::clone(&self.in_context_menu),
            in_drag_loop: Arc::clone(&self.in_drag_loop),
        }));

        unsafe {
            let _ = SetWindowSubclass(
                parent_hwnd,
                Some(parent_subclass_proc),
                PARENT_SUBCLASS_ID,
                ctx_ptr as usize,
            );
        }

        let font = HFONT(font_val as *mut c_void);
        let left_hwnd = create_single_listview(parent_hwnd, LEFT_LISTVIEW_ID, true, font, ctx_ptr);
        let right_hwnd =
            create_single_listview(parent_hwnd, RIGHT_LISTVIEW_ID, false, font, ctx_ptr);

        let mut guard = self.state.lock().unwrap();
        guard.parent_hwnd = parent_hwnd_val;
        guard.subclass_ctx_ptr = ctx_ptr as usize;
        guard.left.hwnd = left_hwnd.0 as isize;
        guard.right.hwnd = right_hwnd.0 as isize;
    }
}

#[cfg(test)]
thread_local! {
    static REGISTERED_DROP_TARGETS: std::cell::RefCell<HashMap<isize, IDropTarget>> =
        std::cell::RefCell::new(HashMap::new());
}

unsafe fn teardown_win32_controls(
    left_hwnd_val: isize,
    right_hwnd_val: isize,
    parent_hwnd_val: isize,
    subclass_ctx_ptr: usize,
) {
    unsafe {
        for child_val in [left_hwnd_val, right_hwnd_val] {
            if child_val != 0 {
                #[cfg(test)]
                REGISTERED_DROP_TARGETS.with(|map| {
                    map.borrow_mut().remove(&child_val);
                });
                let child = HWND(child_val as *mut c_void);
                let _ = RevokeDragDrop(child);
                let _ = RemoveWindowSubclass(child, Some(child_subclass_proc), CHILD_SUBCLASS_ID);
                let _ = DestroyWindow(child);
            }
        }
        if parent_hwnd_val != 0 {
            let parent = HWND(parent_hwnd_val as *mut c_void);
            let _ = RemoveWindowSubclass(parent, Some(parent_subclass_proc), PARENT_SUBCLASS_ID);
        }
        if subclass_ctx_ptr != 0 {
            let _ = Box::from_raw(subclass_ctx_ptr as *mut SubclassContext);
        }
    }
}

impl Drop for HostInner {
    fn drop(&mut self) {
        unsafe {
            teardown_win32_controls(
                self.left.hwnd,
                self.right.hwnd,
                self.parent_hwnd,
                self.subclass_ctx_ptr,
            );
            self.left.hwnd = 0;
            self.right.hwnd = 0;
            self.parent_hwnd = 0;
            self.subclass_ctx_ptr = 0;
            if self.ui_font != 0 {
                let _ = DeleteObject(HGDIOBJ(self.ui_font as *mut c_void));
                self.ui_font = 0;
            }
        }
    }
}

#[derive(Clone)]
struct SubclassContext {
    state: Weak<Mutex<HostInner>>,
    suppress_selection: Arc<AtomicBool>,
    in_context_menu: Arc<AtomicBool>,
    in_drag_loop: Arc<AtomicBool>,
}

fn create_message_font() -> isize {
    unsafe {
        let mut ncm = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut c_void),
            Default::default(),
        )
        .is_ok()
        {
            let hfont = CreateFontIndirectW(&ncm.lfMessageFont);
            hfont.0 as isize
        } else {
            0
        }
    }
}

fn create_single_listview(
    parent_hwnd: HWND,
    control_id: usize,
    is_local: bool,
    font: HFONT,
    ctx_ptr: *mut SubclassContext,
) -> HWND {
    let style = WINDOW_STYLE(
        WS_CHILD.0
            | WS_TABSTOP.0
            | LVS_REPORT
            | LVS_OWNERDATA
            | LVS_SHAREIMAGELISTS
            | LVS_SHOWSELALWAYS
            | LVS_EDITLABELS,
    );
    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WC_LISTVIEWW,
            w!(""),
            style,
            0,
            0,
            100,
            100,
            Some(parent_hwnd),
            Some(HMENU(control_id as *mut c_void)),
            Some(hinstance.into()),
            None,
        )
        .unwrap_or_default()
    };
    if hwnd.0.is_null() {
        return hwnd;
    }

    unsafe {
        if !font.0.is_null() {
            send_msg(hwnd, WM_SETFONT, font.0 as usize, 1);
        }
        let ex_style = LVS_EX_DOUBLEBUFFER | LVS_EX_FULLROWSELECT | LVS_EX_HEADERDRAGDROP;
        send_msg(
            hwnd,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            ex_style as usize,
            ex_style as isize,
        );

        insert_initial_columns(hwnd);
        let state_weak = (*ctx_ptr).state.clone();
        let dt: IDropTarget = PaneDropTarget::new(hwnd.0 as isize, is_local, state_weak).into();
        if RegisterDragDrop(hwnd, &dt).is_ok() {
            #[cfg(test)]
            REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow_mut().insert(hwnd.0 as isize, dt.clone());
            });
        }
        let _ = SetWindowSubclass(
            hwnd,
            Some(child_subclass_proc),
            CHILD_SUBCLASS_ID,
            ctx_ptr as usize,
        );
    }

    hwnd
}

pub const MODIFIED_COLUMN_WIDTH_PX: i32 = 175;
pub const SIZE_COLUMN_WIDTH_PX: i32 = 100;

fn insert_initial_columns(hwnd: HWND) {
    let t = i18n();
    let cols = [
        (t.col_name(), 260, LVCFMT_LEFT),
        (t.col_modified(), MODIFIED_COLUMN_WIDTH_PX, LVCFMT_LEFT),
        (t.col_size(), SIZE_COLUMN_WIDTH_PX, LVCFMT_RIGHT),
    ];
    for (idx, (label, width, fmt)) in cols.into_iter().enumerate() {
        let mut wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt,
            cx: width,
            pszText: PWSTR(wide.as_mut_ptr()),
            ..Default::default()
        };
        unsafe {
            send_msg(hwnd, LVM_INSERTCOLUMNW, idx, &col as *const _ as isize);
        }
    }
}

fn resize_columns_to_width(hwnd: HWND, total_width: i32) {
    let mod_w = MODIFIED_COLUMN_WIDTH_PX;
    let size_w = SIZE_COLUMN_WIDTH_PX;
    let scrollbar_pad = 22;
    let name_w = (total_width - mod_w - size_w - scrollbar_pad).max(120);
    unsafe {
        send_msg(hwnd, LVM_SETCOLUMNWIDTH, 0, name_w as isize);
        send_msg(hwnd, LVM_SETCOLUMNWIDTH, 1, mod_w as isize);
        send_msg(hwnd, LVM_SETCOLUMNWIDTH, 2, size_w as isize);
    }
}

unsafe fn apply_uxtheme_dark_mode(hwnd: HWND, header_hwnd: HWND, is_dark: bool) {
    unsafe {
        let hmod = GetModuleHandleW(w!("uxtheme.dll"))
            .or_else(|_| LoadLibraryW(w!("uxtheme.dll")))
            .unwrap_or_default();
        if hmod.is_invalid() {
            return;
        }

        // Ordinal 135: SetPreferredAppMode(mode: i32) -> i32 (2 = ForceDark, 3 = ForceLight)
        if let Some(proc) = GetProcAddress(hmod, windows::core::PCSTR(135usize as *const u8)) {
            let set_app_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(proc);
            let _ = set_app_mode(if is_dark { 2 } else { 3 });
        }
        // Ordinal 133: AllowDarkModeForWindow(hwnd: HWND, allow: bool) -> bool
        if let Some(proc) = GetProcAddress(hmod, windows::core::PCSTR(133usize as *const u8)) {
            let allow_dark: unsafe extern "system" fn(HWND, bool) -> bool =
                std::mem::transmute(proc);
            let _ = allow_dark(hwnd, is_dark);
            if !header_hwnd.0.is_null() {
                let _ = allow_dark(header_hwnd, is_dark);
            }
        }
        // Ordinal 136: FlushMenuThemes()
        if let Some(proc) = GetProcAddress(hmod, windows::core::PCSTR(136usize as *const u8)) {
            let flush_menus: unsafe extern "system" fn() = std::mem::transmute(proc);
            flush_menus();
        }
    }
}

fn apply_listview_theme(hwnd: HWND, is_dark: bool) {
    let (bg, fg) = if is_dark {
        (
            rgb_colorref(0x11, 0x13, 0x18),
            rgb_colorref(0xf1, 0xf5, 0xf9),
        )
    } else {
        (
            rgb_colorref(0xf8, 0xfa, 0xfc),
            rgb_colorref(0x0f, 0x17, 0x2a),
        )
    };

    unsafe {
        let header_hwnd = HWND(send_msg(hwnd, LVM_GETHEADER, 0, 0).0 as *mut c_void);
        apply_uxtheme_dark_mode(hwnd, header_hwnd, is_dark);

        let theme_name = if is_dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        };
        let _ = SetWindowTheme(hwnd, theme_name, None);
        if !header_hwnd.0.is_null() {
            let header_theme = if is_dark {
                w!("DarkMode_ItemsView")
            } else {
                w!("ItemsView")
            };
            let _ = SetWindowTheme(header_hwnd, header_theme, None);
        }
        send_msg(hwnd, LVM_SETBKCOLOR, 0, bg.0 as isize);
        send_msg(hwnd, LVM_SETTEXTBKCOLOR, 0, bg.0 as isize);
        send_msg(hwnd, LVM_SETTEXTCOLOR, 0, fg.0 as isize);

        if !header_hwnd.0.is_null() {
            let _ = InvalidateRect(Some(header_hwnd), None, true);
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn rgb_colorref(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn update_column_headers_and_sort(
    hwnd: HWND,
    labels: &(String, String, String),
    sort_col: SortColumn,
    ascending: bool,
) {
    let texts = [&labels.0, &labels.1, &labels.2];
    for (idx, text) in texts.iter().enumerate() {
        let mut wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT,
            pszText: PWSTR(wide.as_mut_ptr()),
            ..Default::default()
        };
        unsafe {
            send_msg(hwnd, LVM_SETCOLUMNW, idx, &col as *const _ as isize);
        }
    }

    unsafe {
        let header = HWND(send_msg(hwnd, LVM_GETHEADER, 0, 0).0 as *mut c_void);
        if header.0.is_null() {
            return;
        }
        let active_idx = match sort_col {
            SortColumn::Name => 0,
            SortColumn::Modified => 1,
            SortColumn::Size => 2,
        };
        for idx in 0..3 {
            let mut item = HDITEMW {
                mask: HDI_FORMAT,
                ..Default::default()
            };
            let _ = send_msg(header, HDM_GETITEMW, idx, &mut item as *mut _ as isize);
            let mut fmt_bits = item.fmt.0 & !(HDF_SORTUP.0 | HDF_SORTDOWN.0);
            if idx == 2 {
                fmt_bits |= HDF_RIGHT.0 | HDF_STRING.0;
            } else {
                fmt_bits |= HDF_LEFT.0 | HDF_STRING.0;
            }
            if idx == active_idx {
                fmt_bits |= if ascending {
                    HDF_SORTUP.0
                } else {
                    HDF_SORTDOWN.0
                };
            }
            item.fmt = HEADER_CONTROL_FORMAT_FLAGS(fmt_bits);
            let _ = send_msg(header, HDM_SETITEMW, idx, &item as *const _ as isize);
        }
        let _ = InvalidateRect(Some(header), None, true);
    }
}

fn sync_listview_selection(hwnd: HWND, rows: &[NativeRowViewModel], selected: &HashSet<&str>) {
    let mut first_selected: Option<usize> = None;
    for (idx, row) in rows.iter().enumerate() {
        let want_sel = !row.is_parent_row && selected.contains(row.path.as_str());
        if want_sel && first_selected.is_none() {
            first_selected = Some(idx);
        }
        let state = if want_sel {
            LVIS_SELECTED
        } else {
            Default::default()
        };
        let lvi = LVITEMW {
            stateMask: LVIS_SELECTED,
            state,
            ..Default::default()
        };
        unsafe {
            send_msg(hwnd, LVM_SETITEMSTATE, idx, &lvi as *const _ as isize);
        }
    }
    if let Some(first_idx) = first_selected {
        unsafe {
            send_msg(hwnd, LVM_ENSUREVISIBLE, first_idx, 0);
        }
    }
}

fn collect_selected_paths_from_hwnd(hwnd: HWND, rows: &[NativeRowViewModel]) -> Vec<String> {
    let mut out = Vec::new();
    let mut idx: isize = -1;
    loop {
        idx = unsafe { send_msg(hwnd, LVM_GETNEXTITEM, idx as usize, LVNI_SELECTED as isize).0 };
        if idx < 0 {
            break;
        }
        if let Some(row) = rows.get(idx as usize) {
            if !row.is_parent_row {
                out.push(row.path.clone());
            }
        }
    }
    out
}

unsafe extern "system" fn parent_subclass_proc(
    hwnd: HWND,
    umsg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    dwrefdata: usize,
) -> LRESULT {
    unsafe {
        if matches!(umsg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
            let _ = SetFocus(Some(hwnd));
        }
        if umsg == WM_NOTIFY && lparam.0 != 0 && dwrefdata != 0 {
            let ctx = (&*(dwrefdata as *const SubclassContext)).clone();
            let hdr = &*(lparam.0 as *const NMHDR);
            let from_val = hdr.hwndFrom.0 as isize;
            let pane_side = ctx.state.upgrade().and_then(|state| {
                let guard = state.lock().unwrap();
                if from_val != 0 && from_val == guard.left.hwnd {
                    Some(true)
                } else if from_val != 0 && from_val == guard.right.hwnd {
                    Some(false)
                } else {
                    None
                }
            });

            if let Some(is_local) = pane_side
                && let Some(res) =
                    handle_listview_notify(&ctx, hdr.hwndFrom, is_local, hdr.code, lparam)
            {
                return res;
            }
        }

        DefSubclassProc(hwnd, umsg, wparam, lparam)
    }
}

unsafe fn handle_listview_notify(
    ctx: &SubclassContext,
    lv_hwnd: HWND,
    is_local: bool,
    code: u32,
    lparam: LPARAM,
) -> Option<LRESULT> {
    unsafe {
        match code {
            LVN_GETDISPINFOW => {
                let state = ctx.state.upgrade()?;
                let di = &mut *(lparam.0 as *mut NMLVDISPINFOW);
                let row_idx = di.item.iItem as usize;
                let sub_item = di.item.iSubItem;

                let mut guard = state.lock().unwrap();
                let row_opt = if is_local {
                    guard.left.rows.get(row_idx).cloned()
                } else {
                    guard.right.rows.get(row_idx).cloned()
                };

                if let Some(row) = row_opt {
                    if (di.item.mask & LVIF_TEXT) != Default::default()
                        && !di.item.pszText.is_null()
                        && di.item.cchTextMax > 0
                    {
                        let text = match sub_item {
                            0 => row.name.as_str(),
                            1 => row.modified_text.as_str(),
                            2 => row.size_text.as_str(),
                            _ => "",
                        };
                        let max_chars = (di.item.cchTextMax as usize).saturating_sub(1);
                        let mut count = 0usize;
                        let dst = di.item.pszText.0;
                        for unit in text.encode_utf16().take(max_chars) {
                            *dst.add(count) = unit;
                            count += 1;
                        }
                        *dst.add(count) = 0;
                    }

                    if sub_item == 0 && (di.item.mask & LVIF_IMAGE) != Default::default() {
                        let is_drive_or_bucket =
                            row.is_bucket || (row.is_dir && row.name.ends_with(':'));
                        di.item.iImage = guard.icon_cache.icon_index_for(
                            row.is_dir,
                            is_drive_or_bucket,
                            row.is_parent_row,
                            &row.extension,
                        );
                    }
                }
                Some(LRESULT(0))
            }

            LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
                if ctx.suppress_selection.load(Ordering::SeqCst) {
                    return Some(LRESULT(0));
                }
                if code == LVN_ITEMCHANGED {
                    let nmlv = &*(lparam.0 as *const NMLISTVIEW);
                    if (nmlv.uChanged & LVIF_STATE) == Default::default() {
                        return Some(LRESULT(0));
                    }
                }
                let state = ctx.state.upgrade()?;
                let rows = {
                    let guard = state.lock().unwrap();
                    if is_local {
                        Arc::clone(&guard.left.rows)
                    } else {
                        Arc::clone(&guard.right.rows)
                    }
                };
                let selected = collect_selected_paths_from_hwnd(lv_hwnd, &rows);
                let mut guard = state.lock().unwrap();
                let pane = if is_local {
                    &mut guard.left
                } else {
                    &mut guard.right
                };
                if pane.selected_paths != selected {
                    pane.selected_paths = selected.clone();
                    guard.events.push(NativePaneEvent::SelectionChanged {
                        is_local,
                        selected_paths: selected,
                    });
                }
                Some(LRESULT(0))
            }

            NM_DBLCLK => {
                let state = ctx.state.upgrade()?;
                let nmia = &*(lparam.0 as *const NMITEMACTIVATE);
                if nmia.iItem >= 0 {
                    let mut guard = state.lock().unwrap();
                    let (has_parent, entries) = if is_local {
                        (guard.left.has_parent, Arc::clone(&guard.left.entries))
                    } else {
                        (guard.right.has_parent, Arc::clone(&guard.right.entries))
                    };
                    match map_row_index_to_entry(nmia.iItem as usize, has_parent, &entries) {
                        Some(Err(())) => {
                            guard.events.push(NativePaneEvent::NavigateUp { is_local })
                        }
                        Some(Ok(entry)) => guard.events.push(NativePaneEvent::ActivateEntry {
                            is_local,
                            entry: entry.clone(),
                        }),
                        None => {}
                    }
                }
                Some(LRESULT(0))
            }

            LVN_COLUMNCLICK => {
                let state = ctx.state.upgrade()?;
                let nmlv = &*(lparam.0 as *const NMLISTVIEW);
                let col = match nmlv.iSubItem {
                    0 => Some(SortColumn::Name),
                    1 => Some(SortColumn::Modified),
                    2 => Some(SortColumn::Size),
                    _ => None,
                };
                if let Some(column) = col {
                    let mut guard = state.lock().unwrap();
                    guard
                        .events
                        .push(NativePaneEvent::SortChanged { is_local, column });
                }
                Some(LRESULT(0))
            }

            LVN_BEGINLABELEDITW => {
                let state = ctx.state.upgrade()?;
                let di = &*(lparam.0 as *const NMLVDISPINFOW);
                if di.item.iItem < 0 {
                    return Some(LRESULT(1));
                }
                let mut guard = state.lock().unwrap();
                let pane = if is_local {
                    &mut guard.left
                } else {
                    &mut guard.right
                };
                match map_row_index_to_entry(di.item.iItem as usize, pane.has_parent, &pane.entries)
                {
                    Some(Ok(entry)) if !matches!(entry.kind, crate::models::FileKind::Bucket) => {
                        pane.editing_original_path = Some(entry.path.clone());
                        Some(LRESULT(0))
                    }
                    _ => {
                        pane.editing_original_path = None;
                        Some(LRESULT(1))
                    }
                }
            }

            LVN_ENDLABELEDITW => {
                let state = ctx.state.upgrade()?;
                let di = &*(lparam.0 as *const NMLVDISPINFOW);
                let mut guard = state.lock().unwrap();
                let (tracked_path, has_parent, entries) = if is_local {
                    (
                        guard.left.editing_original_path.take(),
                        guard.left.has_parent,
                        Arc::clone(&guard.left.entries),
                    )
                } else {
                    (
                        guard.right.editing_original_path.take(),
                        guard.right.has_parent,
                        Arc::clone(&guard.right.entries),
                    )
                };
                if !di.item.pszText.is_null() {
                    let edited = di.item.pszText.to_string().unwrap_or_default();
                    let fallback_row = (di.item.iItem >= 0).then_some(di.item.iItem as usize);
                    if let Some(entry) = resolve_inline_rename_entry(
                        tracked_path.as_deref(),
                        fallback_row,
                        has_parent,
                        &entries,
                    ) {
                        if let Some(new_name) = should_commit_inline_rename(&entry.name, &edited) {
                            guard.events.push(NativePaneEvent::InlineRenameCommitted {
                                is_local,
                                original_path: entry.path.clone(),
                                new_name,
                            });
                            return Some(LRESULT(1));
                        }
                    }
                }
                Some(LRESULT(0))
            }

            LVN_KEYDOWN => {
                let kd = &*(lparam.0 as *const NMLVKEYDOWN);
                let vk = kd.wVKey;
                let ctrl_down = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;

                if ctrl_down && vk == VK_A.0 {
                    let lvi = LVITEMW {
                        stateMask: LVIS_SELECTED,
                        state: LVIS_SELECTED,
                        ..Default::default()
                    };
                    send_msg(
                        lv_hwnd,
                        LVM_SETITEMSTATE,
                        usize::MAX,
                        &lvi as *const _ as isize,
                    );
                    return Some(LRESULT(0));
                }

                if vk == VK_F2.0 {
                    let focused =
                        send_msg(lv_hwnd, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).0;
                    if focused >= 0 {
                        let _ = SetFocus(Some(lv_hwnd));
                        send_msg(lv_hwnd, LVM_EDITLABELW, focused as usize, 0);
                    }
                } else if vk == VK_ESCAPE.0 {
                    let state = ctx.state.upgrade()?;
                    let mut guard = state.lock().unwrap();
                    guard
                        .events
                        .push(NativePaneEvent::CancelPending { is_local });
                } else if vk == VK_BACK.0 {
                    let state = ctx.state.upgrade()?;
                    let mut guard = state.lock().unwrap();
                    guard.events.push(NativePaneEvent::NavigateUp { is_local });
                } else if vk == VK_DELETE.0 {
                    let state = ctx.state.upgrade()?;
                    let mut guard = state.lock().unwrap();
                    guard.events.push(NativePaneEvent::ContextMenuCommand {
                        is_local,
                        action: NativeContextMenuAction::DeleteSelected,
                    });
                } else if vk == VK_RETURN.0 {
                    let focused =
                        send_msg(lv_hwnd, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).0;
                    if focused >= 0 {
                        let state = ctx.state.upgrade()?;
                        let mut guard = state.lock().unwrap();
                        let (has_parent, entries) = if is_local {
                            (guard.left.has_parent, Arc::clone(&guard.left.entries))
                        } else {
                            (guard.right.has_parent, Arc::clone(&guard.right.entries))
                        };
                        match map_row_index_to_entry(focused as usize, has_parent, &entries) {
                            Some(Err(())) => {
                                guard.events.push(NativePaneEvent::NavigateUp { is_local })
                            }
                            Some(Ok(entry)) => guard.events.push(NativePaneEvent::ActivateEntry {
                                is_local,
                                entry: entry.clone(),
                            }),
                            None => {}
                        }
                    }
                }
                Some(LRESULT(0))
            }

            NM_RCLICK => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let packed_pt =
                    ((pt.y as i16 as u16 as usize) << 16) | (pt.x as i16 as u16 as usize);
                let _ = PostMessageW(
                    Some(lv_hwnd),
                    WM_APP_SHOW_CONTEXT_MENU,
                    WPARAM(usize::from(is_local)),
                    LPARAM(packed_pt as isize),
                );
                Some(LRESULT(1))
            }

            LVN_BEGINDRAG => {
                let nmlv = &*(lparam.0 as *const NMLISTVIEW);
                start_pane_drag(
                    ctx.state.clone(),
                    Arc::clone(&ctx.suppress_selection),
                    Arc::clone(&ctx.in_drag_loop),
                    lv_hwnd,
                    is_local,
                    nmlv,
                );
                Some(LRESULT(0))
            }

            _ => None,
        }
    }
}

unsafe extern "system" fn child_subclass_proc(
    hwnd: HWND,
    umsg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uidsubclass: usize,
    dwrefdata: usize,
) -> LRESULT {
    unsafe {
        if dwrefdata != 0 {
            let ctx = (&*(dwrefdata as *const SubclassContext)).clone();
            let is_local_opt = ctx.state.upgrade().map(|state| {
                let guard = state.lock().unwrap();
                hwnd.0 as isize == guard.left.hwnd
            });
            if let Some(is_local) = is_local_opt {
                match umsg {
                    WM_NOTIFY if lparam.0 != 0 => {
                        let hdr = &*(lparam.0 as *const NMHDR);
                        if hdr.code == NM_CUSTOMDRAW {
                            let header_hwnd =
                                HWND(send_msg(hwnd, LVM_GETHEADER, 0, 0).0 as *mut c_void);
                            if !header_hwnd.0.is_null()
                                && hdr.hwndFrom == header_hwnd
                                && let Some(state) = ctx.state.upgrade()
                            {
                                return handle_header_custom_draw(
                                    &state,
                                    is_local,
                                    header_hwnd,
                                    lparam,
                                );
                            }
                        }
                    }
                    WM_CONTEXTMENU => {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                        if x == -1 && y == -1 {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            let packed_pt = ((pt.y as i16 as u16 as usize) << 16)
                                | (pt.x as i16 as u16 as usize);
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_APP_SHOW_CONTEXT_MENU,
                                WPARAM(usize::from(is_local)),
                                LPARAM(packed_pt as isize),
                            );
                            return LRESULT(0);
                        }
                    }
                    WM_APP_SHOW_CONTEXT_MENU => {
                        let Some(_menu_guard) = AtomicFlagGuard::acquire(&ctx.in_context_menu)
                        else {
                            return LRESULT(0);
                        };
                        let _ = ReleaseCapture();
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                        let menu_is_local = wparam.0 != 0;
                        show_pane_context_menu(&ctx.state, hwnd, menu_is_local, POINT { x, y });
                        return LRESULT(0);
                    }
                    _ => {}
                }
            }
        }

        DefSubclassProc(hwnd, umsg, wparam, lparam)
    }
}

unsafe fn handle_header_custom_draw(
    state: &Arc<Mutex<HostInner>>,
    is_local: bool,
    header_hwnd: HWND,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let nmcd = &mut *(lparam.0 as *mut NMCUSTOMDRAW);
        let stage = nmcd.dwDrawStage;

        let (ui_font, is_dark, labels, sort_col, sort_asc) = {
            let guard = state.lock().unwrap();
            let pane = if is_local { &guard.left } else { &guard.right };
            (
                guard.ui_font,
                pane.is_dark.unwrap_or(true),
                pane.header_labels.clone(),
                pane.sort_col,
                pane.sort_ascending,
            )
        };

        let (bg_color, border_color) = if is_dark {
            (
                rgb_colorref(0x16, 0x19, 0x22),
                rgb_colorref(0x26, 0x2b, 0x38),
            )
        } else {
            (
                rgb_colorref(0xf1, 0xf5, 0xf9),
                rgb_colorref(0xe2, 0xe8, 0xf0),
            )
        };

        if stage == CDDS_PREPAINT {
            let mut client_rc = RECT::default();
            if GetClientRect(header_hwnd, &mut client_rc).is_ok() {
                let bg_brush = CreateSolidBrush(bg_color);
                let _ = FillRect(nmcd.hdc, &client_rc, bg_brush);
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));

                let border_rc = RECT {
                    left: client_rc.left,
                    top: (client_rc.bottom - 1).max(client_rc.top),
                    right: client_rc.right,
                    bottom: client_rc.bottom,
                };
                let border_brush = CreateSolidBrush(border_color);
                let _ = FillRect(nmcd.hdc, &border_rc, border_brush);
                let _ = DeleteObject(HGDIOBJ(border_brush.0));
            }
            return LRESULT((CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize);
        }

        if stage == CDDS_ITEMPREPAINT {
            let col_idx = nmcd.dwItemSpec;
            let rc = nmcd.rc;

            let bg_brush = CreateSolidBrush(bg_color);
            let _ = FillRect(nmcd.hdc, &rc, bg_brush);
            let _ = DeleteObject(HGDIOBJ(bg_brush.0));

            let border_brush = CreateSolidBrush(border_color);
            let bottom_rc = RECT {
                left: rc.left,
                top: (rc.bottom - 1).max(rc.top),
                right: rc.right,
                bottom: rc.bottom,
            };
            let _ = FillRect(nmcd.hdc, &bottom_rc, border_brush);

            let right_sep_rc = RECT {
                left: (rc.right - 1).max(rc.left),
                top: rc.top + 4,
                right: rc.right,
                bottom: (rc.bottom - 4).max(rc.top + 4),
            };
            let _ = FillRect(nmcd.hdc, &right_sep_rc, border_brush);
            let _ = DeleteObject(HGDIOBJ(border_brush.0));

            let active_idx = match sort_col {
                SortColumn::Name => 0,
                SortColumn::Modified => 1,
                SortColumn::Size => 2,
            };
            let base_label = match col_idx {
                0 => labels.0.as_str(),
                1 => labels.1.as_str(),
                2 => labels.2.as_str(),
                _ => "",
            };
            let full_text = if col_idx == active_idx {
                let arrow = if sort_asc { " ▲" } else { " ▼" };
                format!("{base_label}{arrow}")
            } else {
                base_label.to_string()
            };

            let fg_color = if is_dark {
                if col_idx == active_idx {
                    rgb_colorref(0xf8, 0xfa, 0xfc)
                } else {
                    rgb_colorref(0xe2, 0xe8, 0xf0)
                }
            } else if col_idx == active_idx {
                rgb_colorref(0x0f, 0x17, 0x2a)
            } else {
                rgb_colorref(0x33, 0x41, 0x55)
            };

            let prev_font = if ui_font != 0 {
                Some(SelectObject(nmcd.hdc, HGDIOBJ(ui_font as *mut c_void)))
            } else {
                None
            };
            let _ = SetBkMode(nmcd.hdc, TRANSPARENT);
            let _ = SetTextColor(nmcd.hdc, fg_color);

            let mut wide: Vec<u16> = full_text.encode_utf16().collect();
            let mut text_rc = RECT {
                left: rc.left + 8,
                top: rc.top,
                right: (rc.right - 8).max(rc.left + 8),
                bottom: (rc.bottom - 1).max(rc.top),
            };
            let align = if col_idx == 2 { DT_RIGHT } else { DT_LEFT };
            let _ = DrawTextW(
                nmcd.hdc,
                &mut wide,
                &mut text_rc,
                align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            if let Some(old) = prev_font {
                let _ = SelectObject(nmcd.hdc, old);
            }

            return LRESULT(CDRF_SKIPDEFAULT as isize);
        }

        LRESULT(CDRF_DODEFAULT as isize)
    }
}

struct AtomicFlagGuard {
    flag: Arc<AtomicBool>,
}

impl AtomicFlagGuard {
    fn acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        if flag.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(Self {
                flag: Arc::clone(flag),
            })
        }
    }
}

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

struct PreparedDrag {
    current_path: String,
    source_paths: Vec<String>,
    selected_entries: Vec<FileEntry>,
    remote_drag_ctx: Option<RemoteDragContext>,
    sys_image_list: isize,
    primary_icon_idx: i32,
    primary_label: String,
    ui_font: isize,
}

unsafe fn prepare_pane_drag(
    state: &Arc<Mutex<HostInner>>,
    suppress_selection: &AtomicBool,
    lv_hwnd: HWND,
    is_local: bool,
    dragged_row: i32,
) -> Option<PreparedDrag> {
    let (current_path, rows, has_parent, entries, remote_drag_ctx, sys_image_list, ui_font) = {
        let guard = state.lock().unwrap();
        let pane = if is_local { &guard.left } else { &guard.right };
        (
            pane.current_path.clone(),
            Arc::clone(&pane.rows),
            pane.has_parent,
            Arc::clone(&pane.entries),
            pane.remote_drag_ctx.clone(),
            guard.icon_cache.sys_image_list,
            guard.ui_font,
        )
    };

    if is_local && current_path.trim() == "/" {
        return None;
    }

    let selected_paths = collect_selected_paths_from_hwnd(lv_hwnd, &rows);
    let source_paths =
        resolve_drag_source_paths(&selected_paths, dragged_row, has_parent, &entries);
    if source_paths.is_empty() {
        return None;
    }

    // If the drag began on a valid unselected row, select solely that row so SysListView32's
    // visual drag selection matches `source_paths` without intermediate LVN_ITEMCHANGED chatter.
    if dragged_row >= 0 {
        let is_dragged_selected = (unsafe {
            send_msg(
                lv_hwnd,
                LVM_GETITEMSTATE,
                dragged_row as usize,
                LVIS_SELECTED.0 as isize,
            )
            .0 as u32
        } & LVIS_SELECTED.0)
            != 0;
        if !is_dragged_selected {
            let sel_set: HashSet<&str> = source_paths.iter().map(String::as_str).collect();
            {
                struct RestoreFlag<'a>(&'a AtomicBool, bool);
                impl Drop for RestoreFlag<'_> {
                    fn drop(&mut self) {
                        self.0.store(self.1, Ordering::SeqCst);
                    }
                }
                let prev = suppress_selection.swap(true, Ordering::SeqCst);
                let _restore = RestoreFlag(suppress_selection, prev);
                sync_listview_selection(lv_hwnd, &rows, &sel_set);
            }
            let mut guard = state.lock().unwrap();
            let pane = if is_local {
                &mut guard.left
            } else {
                &mut guard.right
            };
            if pane.selected_paths != source_paths {
                pane.selected_paths = source_paths.clone();
                guard.events.push(NativePaneEvent::SelectionChanged {
                    is_local,
                    selected_paths: source_paths.clone(),
                });
            }
        }
    }

    let selected_entries: Vec<FileEntry> = resolve_selected_entries(&source_paths, &entries)
        .into_iter()
        .cloned()
        .collect();
    if !is_local && selected_entries.is_empty() {
        return None;
    }

    let primary_row = if dragged_row >= 0 {
        rows.get(dragged_row as usize)
    } else {
        rows.iter().find(|r| r.path == source_paths[0])
    };
    let primary_label = primary_row
        .map(|r| r.name.clone())
        .or_else(|| selected_entries.first().map(|e| e.name.clone()))
        .unwrap_or_default();
    let primary_icon_idx = if let Some(row) = primary_row {
        let is_drive_or_bucket = row.is_bucket || (row.is_dir && row.name.ends_with(':'));
        let mut guard = state.lock().unwrap();
        guard.icon_cache.icon_index_for(
            row.is_dir,
            is_drive_or_bucket,
            row.is_parent_row,
            &row.extension,
        )
    } else {
        -1
    };

    Some(PreparedDrag {
        current_path,
        source_paths,
        selected_entries,
        remote_drag_ctx,
        sys_image_list,
        primary_icon_idx,
        primary_label,
        ui_font,
    })
}

unsafe fn start_pane_drag(
    state_weak: Weak<Mutex<HostInner>>,
    suppress_selection: Arc<AtomicBool>,
    in_drag_loop: Arc<AtomicBool>,
    lv_hwnd: HWND,
    is_local: bool,
    nmlv: &NMLISTVIEW,
) {
    let Some(_drag_guard) = AtomicFlagGuard::acquire(&in_drag_loop) else {
        return;
    };
    let Some(prepared) = (unsafe {
        state_weak.upgrade().and_then(|state| {
            prepare_pane_drag(&state, &suppress_selection, lv_hwnd, is_local, nmlv.iItem)
        })
    }) else {
        return;
    };

    let data_obj = if is_local {
        match unsafe {
            build_local_shell_data_object(&prepared.current_path, &prepared.source_paths)
        } {
            Ok(obj) => obj,
            Err(_) => return,
        }
    } else {
        build_remote_data_object(prepared.selected_entries, prepared.remote_drag_ctx)
    };

    unsafe {
        attach_system_drag_image(
            lv_hwnd,
            nmlv.ptAction,
            &data_obj,
            prepared.sys_image_list,
            prepared.primary_icon_idx,
            &prepared.primary_label,
            prepared.source_paths.len(),
            prepared.ui_font,
        );
        let _ = SHDoDragDrop(
            Some(lv_hwnd),
            &data_obj,
            None::<&IDropSource>,
            DROPEFFECT_COPY,
        );
    }
}

pub(super) struct PidlListGuard(pub(super) Vec<*mut ITEMIDLIST>);

impl PidlListGuard {
    pub(super) fn new() -> Self {
        Self(Vec::new())
    }

    pub(super) fn push(&mut self, pidl: *mut ITEMIDLIST) {
        if !pidl.is_null() {
            self.0.push(pidl);
        }
    }
}

impl Drop for PidlListGuard {
    fn drop(&mut self) {
        unsafe {
            for pidl in self.0.drain(..) {
                if !pidl.is_null() {
                    ILFree(Some(pidl as *const ITEMIDLIST));
                }
            }
        }
    }
}

unsafe fn show_pane_context_menu(
    state_weak: &Weak<Mutex<HostInner>>,
    lv_hwnd: HWND,
    is_local: bool,
    screen_pt: POINT,
) {
    unsafe {
        let Some((parent_hwnd_val, current_path, rows, entries, remote_protocol)) =
            state_weak.upgrade().map(|state| {
                let guard = state.lock().unwrap();
                let pane = if is_local { &guard.left } else { &guard.right };
                (
                    guard.parent_hwnd,
                    pane.current_path.clone(),
                    Arc::clone(&pane.rows),
                    Arc::clone(&pane.entries),
                    pane.remote_protocol,
                )
            })
        else {
            return;
        };
        let selected_paths = collect_selected_paths_from_hwnd(lv_hwnd, &rows);
        let copy_url_spec = if !is_local {
            remote_protocol.map(|protocol| {
                let selected_entries = resolve_selected_entries(&selected_paths, &entries);
                build_copy_url_menu_spec(protocol, &selected_entries, i18n())
            })
        } else {
            None
        };
        let single_is_bucket = selected_paths.len() == 1
            && entries.iter().any(|e| {
                e.path == selected_paths[0] && matches!(e.kind, crate::models::FileKind::Bucket)
            });
        let can_reveal = is_local && can_use_shell_context_menu(&current_path, &selected_paths);
        let owner_hwnd = if parent_hwnd_val != 0 {
            HWND(parent_hwnd_val as *mut c_void)
        } else {
            lv_hwnd
        };

        show_standard_native_hmenu(
            state_weak,
            lv_hwnd,
            owner_hwnd,
            is_local,
            !selected_paths.is_empty(),
            selected_paths.len() == 1 && !single_is_bucket,
            !single_is_bucket,
            can_reveal,
            copy_url_spec.as_ref(),
            screen_pt,
        );
    }
}

pub(super) unsafe fn resolve_shell_menu_pidls(
    parent_dir: &str,
    selected_paths: &[String],
) -> anyhow::Result<(IShellFolder, Vec<*const ITEMIDLIST>, PidlListGuard)> {
    unsafe {
        if selected_paths.is_empty() {
            return Err(anyhow::anyhow!("empty selected_paths"));
        }

        let mut pidl_guard = PidlListGuard::new();
        let mut child_pidls: Vec<*const ITEMIDLIST> = Vec::new();

        if selected_paths.len() == 1 {
            let wpath: Vec<u16> = selected_paths[0]
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut pidl: *mut ITEMIDLIST = null_mut();
            SHParseDisplayName(PCWSTR(wpath.as_ptr()), None, &mut pidl, 0, None)?;
            pidl_guard.push(pidl);

            let mut child_last: *mut ITEMIDLIST = null_mut();
            let folder: IShellFolder = SHBindToParent(pidl, Some(&mut child_last))?;
            child_pidls.push(child_last as *const ITEMIDLIST);
            Ok((folder, child_pidls, pidl_guard))
        } else {
            let wparent: Vec<u16> = parent_dir
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut parent_pidl: *mut ITEMIDLIST = null_mut();
            SHParseDisplayName(PCWSTR(wparent.as_ptr()), None, &mut parent_pidl, 0, None)?;
            pidl_guard.push(parent_pidl);

            let folder: IShellFolder = SHBindToObject(None, parent_pidl, None)?;
            for path in selected_paths {
                let wpath: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
                let mut pidl: *mut ITEMIDLIST = null_mut();
                SHParseDisplayName(PCWSTR(wpath.as_ptr()), None, &mut pidl, 0, None)?;
                if pidl.is_null() {
                    return Err(anyhow::anyhow!("null pidl for {path}"));
                }
                pidl_guard.push(pidl);
                child_pidls.push(ILFindLastID(pidl) as *const ITEMIDLIST);
            }
            Ok((folder, child_pidls, pidl_guard))
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn show_standard_native_hmenu(
    state_weak: &Weak<Mutex<HostInner>>,
    lv_hwnd: HWND,
    owner_hwnd: HWND,
    is_local: bool,
    has_selection: bool,
    can_rename: bool,
    can_transfer: bool,
    can_reveal: bool,
    copy_url_spec: Option<&CopyUrlMenuSpec>,
    screen_pt: POINT,
) {
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let t = i18n();
        let transfer_label = if is_local {
            t.ctx_upload_to_remote()
        } else {
            t.ctx_download_to_local()
        };

        append_menu_str(
            hmenu,
            CMD_TRANSFER,
            transfer_label,
            has_selection && can_transfer,
        );
        append_menu_str(hmenu, CMD_OPEN, t.ctx_open_or_enter(), has_selection);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR(null()));
        append_menu_str(hmenu, CMD_NEW_FOLDER, t.ctx_new_folder(), true);
        append_menu_str(hmenu, CMD_RENAME, t.ctx_rename(), can_rename);
        append_menu_str(hmenu, CMD_DELETE, t.ctx_delete(), has_selection);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR(null()));
        append_menu_str(hmenu, CMD_COPY_PATH, t.ctx_copy_path(), has_selection);
        let mut url_cmds: Vec<(u32, RemoteUrlKind)> = Vec::new();
        if let Some(spec) = copy_url_spec {
            append_copy_url_menu_items(hmenu, spec, &mut url_cmds);
        }
        if is_local {
            append_menu_str(
                hmenu,
                CMD_REVEAL_IN_SHELL,
                t.ctx_reveal_in_shell(),
                can_reveal,
            );
        }
        append_menu_str(hmenu, CMD_REFRESH, t.ctx_refresh(), true);

        let _ = SetForegroundWindow(owner_hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN).0,
            screen_pt.x,
            screen_pt.y,
            owner_hwnd,
            None,
        )
        .0 as u32;
        let _ = PostMessageW(Some(owner_hwnd), WM_NULL, WPARAM(0), LPARAM(0));

        let _ = DestroyMenu(hmenu);
        if cmd != 0 {
            dispatch_custom_menu_cmd(state_weak, lv_hwnd, is_local, cmd, &url_cmds);
        }
    }
}

unsafe fn append_copy_url_menu_items(
    hmenu: HMENU,
    spec: &CopyUrlMenuSpec,
    url_cmds: &mut Vec<(u32, RemoteUrlKind)>,
) {
    let next_id = |cmds: &[(u32, RemoteUrlKind)]| CMD_COPY_URL_BASE + cmds.len() as u32;
    match spec {
        CopyUrlMenuSpec::Single {
            label,
            kind,
            enabled,
        } => {
            let id = next_id(url_cmds);
            url_cmds.push((id, *kind));
            unsafe {
                append_menu_str(hmenu, id, label, *enabled);
            }
        }
        CopyUrlMenuSpec::Submenu {
            label,
            enabled,
            items,
        } => {
            let Ok(submenu) = (unsafe { CreatePopupMenu() }) else {
                return;
            };
            for entry in items {
                match entry {
                    CopyUrlMenuEntry::Action {
                        label,
                        kind,
                        enabled: item_enabled,
                    } => {
                        let id = next_id(url_cmds);
                        url_cmds.push((id, *kind));
                        unsafe {
                            append_menu_str(submenu, id, label, *enabled && *item_enabled);
                        }
                    }
                    CopyUrlMenuEntry::Separator => unsafe {
                        let _ = AppendMenuW(submenu, MF_SEPARATOR, 0, PCWSTR(null()));
                    },
                }
            }
            let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
            let flags = if *enabled {
                MF_POPUP
            } else {
                MF_POPUP | MF_GRAYED
            };
            unsafe {
                if AppendMenuW(hmenu, flags, submenu.0 as usize, PCWSTR(wide.as_ptr())).is_err() {
                    let _ = DestroyMenu(submenu);
                }
            }
        }
    }
}

unsafe fn append_menu_str(hmenu: HMENU, id: u32, label: &str, enabled: bool) {
    unsafe {
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        let flags = if enabled {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let _ = AppendMenuW(hmenu, flags, id as usize, PCWSTR(wide.as_ptr()));
    }
}

unsafe fn dispatch_custom_menu_cmd(
    state_weak: &Weak<Mutex<HostInner>>,
    lv_hwnd: HWND,
    is_local: bool,
    cmd: u32,
    url_cmds: &[(u32, RemoteUrlKind)],
) {
    unsafe {
        if let Some((_, kind)) = url_cmds.iter().find(|(id, _)| *id == cmd) {
            if let Some(state) = state_weak.upgrade() {
                state
                    .lock()
                    .unwrap()
                    .events
                    .push(NativePaneEvent::ContextMenuCommand {
                        is_local,
                        action: NativeContextMenuAction::CopyRemoteUrl(*kind),
                    });
            }
            return;
        }

        if cmd == CMD_RENAME {
            let sel = send_msg(lv_hwnd, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize).0;
            if sel >= 0 {
                let _ = SetFocus(Some(lv_hwnd));
                send_msg(lv_hwnd, LVM_EDITLABELW, sel as usize, 0);
                return;
            }
        }

        let action = match cmd {
            CMD_TRANSFER => Some(NativeContextMenuAction::TransferSelected),
            CMD_OPEN => Some(NativeContextMenuAction::OpenSelected),
            CMD_NEW_FOLDER => Some(NativeContextMenuAction::NewFolder),
            CMD_DELETE => Some(NativeContextMenuAction::DeleteSelected),
            CMD_COPY_PATH => Some(NativeContextMenuAction::CopySelectedPath),
            CMD_REVEAL_IN_SHELL => Some(NativeContextMenuAction::RevealInShell),
            CMD_REFRESH => Some(NativeContextMenuAction::Refresh),
            _ => None,
        };

        if let (Some(act), Some(state)) = (action, state_weak.upgrade()) {
            state
                .lock()
                .unwrap()
                .events
                .push(NativePaneEvent::ContextMenuCommand {
                    is_local,
                    action: act,
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_can_use_shell_context_menu_guards_virtual_drive_root() {
        assert!(!can_use_shell_context_menu("/", &[]));
        assert!(!can_use_shell_context_menu("/", &[r"C:\".to_string()]));
        assert!(!can_use_shell_context_menu(r"C:\Users", &[]));
        assert!(can_use_shell_context_menu(
            r"C:\Users",
            &[r"C:\Users\Admin".to_string()]
        ));
    }

    #[test]
    fn test_system_icon_cache_resolves_valid_indices_for_dir_and_files() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        std::thread::spawn(|| {
            let ole_ok = unsafe { OleInitialize(None).is_ok() };
            let mut cache = ShellIconCache::new();
            let dir_icon = cache.icon_index_for(true, false, true, "");
            let txt_icon = cache.icon_index_for(false, false, false, "txt");
            let exe_icon = cache.icon_index_for(false, false, false, "exe");
            if ole_ok {
                unsafe {
                    OleUninitialize();
                }
            }
            assert!(dir_icon >= 0);
            assert!(txt_icon >= 0);
            assert!(exe_icon >= 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn test_ole_clipboard_initialized_for_drag_drop_on_fresh_thread() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        let ok = std::thread::spawn(|| {
            let _host = PlatformHost::new();
            unsafe { windows::Win32::System::Ole::OleGetClipboard().is_ok() }
        })
        .join()
        .unwrap();
        assert!(ok, "PlatformHost::new must initialize OLE on the UI thread");
    }

    #[test]
    fn test_platform_host_teardown_releases_weak_state_and_syncs_unlocked() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_parent"),
                WS_POPUP,
                0,
                0,
                400,
                300,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");

            let weak = {
                let host = PlatformHost::new();
                let weak = Arc::downgrade(&host.state);
                let snap = NativePaneSnapshot {
                    tab_idx: 0,
                    is_local: true,
                    remote_protocol: None,
                    remote_drag_ctx: None,
                    current_path: r"C:\".to_string(),
                    bounds_px: (0, 0, 360, 240),
                    scale_factor: 1.0,
                    visible: true,
                    is_dark: true,
                    sort_col: SortColumn::Name,
                    sort_ascending: true,
                    has_parent: false,
                    entries_revision: 1,
                    rows: Arc::new(Vec::new()),
                    entries: Arc::new(Vec::new()),
                    selected_paths: Vec::new(),
                };
                host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap);
                assert!(weak.upgrade().is_some());
                weak
            };

            assert!(
                weak.upgrade().is_none(),
                "Dropping PlatformHost must release HostInner without SubclassContext Arc cycles"
            );
            let _ = DestroyWindow(dummy_parent);
        }
    }

    #[test]
    fn test_pidl_guard_frees_allocated_pidls_when_bind_or_parse_fails_early() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        let tmp = std::env::temp_dir();
        let valid_path = tmp.to_string_lossy().to_string();
        let invalid_path = r"Z:\__rustduck_nonexistent_drive_and_file_99999__".to_string();

        let _host = PlatformHost::new();
        let res =
            unsafe { resolve_shell_menu_pidls(&valid_path, &[valid_path.clone(), invalid_path]) };
        assert!(res.is_err());

        let single_ok =
            unsafe { resolve_shell_menu_pidls(&valid_path, std::slice::from_ref(&valid_path)) };
        assert!(single_ok.is_ok());
    }

    #[test]
    fn test_header_custom_draw_renders_light_text_in_dark_mode_on_light_os() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, SelectObject,
        };
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_header_theme"),
                WS_POPUP,
                0,
                0,
                500,
                300,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");
            let _ = ShowWindow(dummy_parent, SW_SHOWNOACTIVATE);

            let host = PlatformHost::new();
            let mut snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: r"C:\".to_string(),
                bounds_px: (0, 0, 480, 260),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: false,
                entries_revision: 1,
                rows: Arc::new(Vec::new()),
                entries: Arc::new(Vec::new()),
                selected_paths: Vec::new(),
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap);

            let lv_hwnd = HWND(host.state.lock().unwrap().left.hwnd as *mut c_void);
            let header_hwnd = HWND(send_msg(lv_hwnd, LVM_GETHEADER, 0, 0).0 as *mut c_void);
            assert!(!header_hwnd.0.is_null());

            let w = 240i32;
            let h = 26i32;
            let hdc_screen = windows::Win32::Graphics::Gdi::GetDC(Some(header_hwnd));
            let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = null_mut();
            let hbm = CreateDIBSection(Some(hdc_mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("CreateDIBSection");
            let old_obj = SelectObject(hdc_mem, HGDIOBJ(hbm.0));

            // Render dark-mode header via WM_PRINTCLIENT (PRF_CLIENT | PRF_ERASEBKGND = 6)
            const WM_PRINTCLIENT: u32 = 0x0318;
            let _ = send_msg(header_hwnd, WM_PRINTCLIENT, hdc_mem.0 as usize, 6);

            let slice = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
            let mut dark_bg_pixels = 0usize;
            let mut bright_text_pixels = 0usize;
            for y in 2..(h - 2) {
                for x in 4..(w - 4) {
                    let px = slice[(y * w + x) as usize] & 0x00FF_FFFF;
                    let r = ((px >> 16) & 0xFF) as u8;
                    let g = ((px >> 8) & 0xFF) as u8;
                    let b = (px & 0xFF) as u8;
                    if r == 0x16 && g == 0x19 && b == 0x22 {
                        dark_bg_pixels += 1;
                    }
                    if r > 180 && g > 180 && b > 180 {
                        bright_text_pixels += 1;
                    }
                }
            }

            // Now switch to Light Mode and verify light background + dark text pixels
            snap.is_dark = false;
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap);
            let _ = send_msg(header_hwnd, WM_PRINTCLIENT, hdc_mem.0 as usize, 6);
            let mut light_bg_pixels = 0usize;
            let mut dark_text_pixels = 0usize;
            for y in 2..(h - 2) {
                for x in 4..(w - 4) {
                    let px = slice[(y * w + x) as usize] & 0x00FF_FFFF;
                    let r = ((px >> 16) & 0xFF) as u8;
                    let g = ((px >> 8) & 0xFF) as u8;
                    let b = (px & 0xFF) as u8;
                    if r == 0xf1 && g == 0xf5 && b == 0xf9 {
                        light_bg_pixels += 1;
                    }
                    if r < 60 && g < 60 && b < 60 {
                        dark_text_pixels += 1;
                    }
                }
            }

            let _ = SelectObject(hdc_mem, old_obj);
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            let _ = DeleteDC(hdc_mem);
            windows::Win32::Graphics::Gdi::ReleaseDC(Some(header_hwnd), hdc_screen);
            let _ = DestroyWindow(dummy_parent);

            assert!(
                dark_bg_pixels > 100 && bright_text_pixels > 10,
                "Expected dark header bg (#161922, got {dark_bg_pixels}) and bright text pixels (got {bright_text_pixels})"
            );
            assert!(
                light_bg_pixels > 100 && dark_text_pixels > 10,
                "Expected light header bg (#f1f5f9, got {light_bg_pixels}) and dark text pixels (got {dark_text_pixels})"
            );
        }
    }

    #[test]
    fn test_nm_rclick_defers_context_menu_and_returns_nonzero_without_blocking() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW};

        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_rclick"),
                WS_POPUP,
                0,
                0,
                400,
                300,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");

            let host = PlatformHost::new();
            let snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: r"C:\".to_string(),
                bounds_px: (0, 0, 360, 240),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: false,
                entries_revision: 1,
                rows: Arc::new(Vec::new()),
                entries: Arc::new(Vec::new()),
                selected_paths: Vec::new(),
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap);
            let lv_hwnd = HWND(host.state.lock().unwrap().left.hwnd as *mut c_void);

            let nmia = NMITEMACTIVATE {
                hdr: NMHDR {
                    hwndFrom: lv_hwnd,
                    idFrom: LEFT_LISTVIEW_ID,
                    code: NM_RCLICK,
                },
                iItem: -1,
                iSubItem: 0,
                ..Default::default()
            };
            let res = send_msg(
                dummy_parent,
                WM_NOTIFY,
                LEFT_LISTVIEW_ID,
                &nmia as *const _ as isize,
            );
            let mut msg = MSG::default();
            let queued = PeekMessageW(
                &mut msg,
                Some(lv_hwnd),
                WM_APP_SHOW_CONTEXT_MENU,
                WM_APP_SHOW_CONTEXT_MENU,
                PM_REMOVE,
            )
            .as_bool();
            let _ = DestroyWindow(dummy_parent);

            assert_eq!(
                res.0, 1,
                "NM_RCLICK must return nonzero (1) immediately and defer popup menu via PostMessageW"
            );
            assert!(
                queued,
                "NM_RCLICK must post WM_APP_SHOW_CONTEXT_MENU to lv_hwnd so WM_RBUTTONDOWN unwinds first"
            );
        }
    }

    #[test]
    fn test_resolve_drag_source_paths_handles_unselected_row_multi_select_and_parent_row() {
        use crate::models::FileKind;

        let entries = vec![
            FileEntry {
                name: "a.txt".into(),
                path: r"C:\work\a.txt".into(),
                kind: FileKind::File,
                size: 10,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "b.txt".into(),
                path: r"C:\work\b.txt".into(),
                kind: FileKind::File,
                size: 20,
                modified_unix: None,
                permissions: None,
            },
            FileEntry {
                name: "my-bucket".into(),
                path: "/my-bucket".into(),
                kind: FileKind::Bucket,
                size: 0,
                modified_unix: None,
                permissions: None,
            },
        ];

        // Row 0 is ".." when has_parent == true -> must not drag anything even if a.txt is selected
        assert!(
            resolve_drag_source_paths(&[r"C:\work\a.txt".to_string()], 0, true, &entries)
                .is_empty()
        );

        // Dragging unselected row 2 ("b.txt" when has_parent == true) while "a.txt" was selected -> drags "b.txt"
        assert_eq!(
            resolve_drag_source_paths(&[r"C:\work\a.txt".to_string()], 2, true, &entries),
            vec![r"C:\work\b.txt".to_string()]
        );

        // Dragging selected row 1 ("a.txt" when has_parent == true) in a multi-selection -> drags entire selection
        let multi = vec![r"C:\work\a.txt".to_string(), r"C:\work\b.txt".to_string()];
        assert_eq!(resolve_drag_source_paths(&multi, 1, true, &entries), multi);

        // Dragging a bucket row (row 3 when has_parent == true) -> must not drag
        assert!(resolve_drag_source_paths(&[], 3, true, &entries).is_empty());
    }

    #[test]
    fn test_left_to_right_drag_and_drop_emits_files_dropped_for_remote_pane() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use super::super::build_native_row_models;
        use super::super::windows_dnd::{
            build_local_shell_data_object, build_remote_data_object, cf_drop_description,
            cf_file_contents, cf_file_group_descriptor_w, implement_com_object,
            read_hdrop_paths_from_data_object,
        };
        use crate::models::FileKind;
        use std::sync::atomic::AtomicUsize;
        use windows::Win32::Foundation::{DRAGDROP_E_ALREADYREGISTERED, POINTL};
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::System::Com::{
            FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IDataObject_Vtbl,
            IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        use windows::Win32::System::Ole::{
            DROPEFFECT_COPY, DROPEFFECT_NONE, RegisterDragDrop, ReleaseStgMedium,
        };
        use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
        use windows::Win32::UI::Controls::{
            LVIR_BOUNDS, LVIS_DROPHILITED, LVM_GETITEMRECT, LVM_GETITEMSTATE,
        };
        use windows::Win32::UI::Shell::{
            DROPIMAGE_COPY, DROPIMAGE_INVALID, DROPDESCRIPTION,
        };
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
        use windows::core::{BOOL, HRESULT, Ref};

        struct SpyRemoteDataObject {
            inner: IDataObject,
            fgd_calls: Arc<AtomicUsize>,
            fc_calls: Arc<AtomicUsize>,
        }

        implement_com_object!(SpyRemoteDataObject => SpyRemoteDataObject_Impl {
            iface0: IDataObject => IDataObject_Vtbl
        });

        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        impl IDataObject_Impl for SpyRemoteDataObject_Impl {
            fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
                if !pformatetcin.is_null() {
                    let cf = unsafe { (*pformatetcin).cfFormat };
                    if cf == cf_file_group_descriptor_w() {
                        self.fgd_calls.fetch_add(1, Ordering::SeqCst);
                    } else if cf == cf_file_contents() {
                        self.fc_calls.fetch_add(1, Ordering::SeqCst);
                    }
                }
                unsafe { self.inner.GetData(pformatetcin) }
            }

            fn GetDataHere(
                &self,
                pformatetc: *const FORMATETC,
                pmedium: *mut STGMEDIUM,
            ) -> windows::core::Result<()> {
                unsafe { self.inner.GetDataHere(pformatetc, pmedium) }
            }

            fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
                if !pformatetc.is_null() {
                    let cf = unsafe { (*pformatetc).cfFormat };
                    if cf == cf_file_group_descriptor_w() {
                        self.fgd_calls.fetch_add(1, Ordering::SeqCst);
                    } else if cf == cf_file_contents() {
                        self.fc_calls.fetch_add(1, Ordering::SeqCst);
                    }
                }
                unsafe { self.inner.QueryGetData(pformatetc) }
            }

            fn GetCanonicalFormatEtc(
                &self,
                pformatectin: *const FORMATETC,
                pformatetcout: *mut FORMATETC,
            ) -> HRESULT {
                unsafe { self.inner.GetCanonicalFormatEtc(pformatectin, pformatetcout) }
            }

            fn SetData(
                &self,
                pformatetc: *const FORMATETC,
                pmedium: *const STGMEDIUM,
                frelease: BOOL,
            ) -> windows::core::Result<()> {
                unsafe { self.inner.SetData(pformatetc, pmedium, frelease.as_bool()) }
            }

            fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
                unsafe { self.inner.EnumFormatEtc(dwdirection) }
            }

            fn DAdvise(
                &self,
                pformatetc: *const FORMATETC,
                advf: u32,
                padvsink: Ref<IAdviseSink>,
            ) -> windows::core::Result<u32> {
                unsafe { self.inner.DAdvise(pformatetc, advf, padvsink.as_ref()) }
            }

            fn DUnadvise(&self, dwconnection: u32) -> windows::core::Result<()> {
                unsafe { self.inner.DUnadvise(dwconnection) }
            }

            fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
                unsafe { self.inner.EnumDAdvise() }
            }
        }

        fn utf16_slice_to_string(buf: &[u16]) -> String {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..len])
        }

        unsafe fn read_test_drop_description(
            data_obj: &IDataObject,
        ) -> windows::core::Result<DROPDESCRIPTION> {
            use windows::Win32::System::Com::{DVASPECT_CONTENT, TYMED_HGLOBAL};

            let fmt = FORMATETC {
                cfFormat: cf_drop_description(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut med = unsafe { data_obj.GetData(&fmt)? };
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

        unsafe fn item_center_screen(hwnd: HWND, row: usize) -> POINTL {
            let mut rc = RECT {
                left: LVIR_BOUNDS as i32,
                ..Default::default()
            };
            let _ = unsafe { send_msg(hwnd, LVM_GETITEMRECT, row, &mut rc as *mut _ as isize) };
            let mut pt = POINT {
                x: (rc.left + rc.right) / 2,
                y: (rc.top + rc.bottom) / 2,
            };
            let _ = unsafe { ClientToScreen(hwnd, &mut pt) };
            POINTL { x: pt.x, y: pt.y }
        }

        unsafe fn empty_area_screen(hwnd: HWND) -> POINTL {
            let mut rc = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rc) };
            let mut pt = POINT {
                x: (rc.left + rc.right) / 2,
                y: (rc.bottom - 12).max(rc.top + 80),
            };
            let _ = unsafe { ClientToScreen(hwnd, &mut pt) };
            POINTL { x: pt.x, y: pt.y }
        }

        unsafe {
            let tmp_dir = tempfile::tempdir().expect("tempdir");
            let upload_file_path = tmp_dir.path().join("upload_me.txt");
            std::fs::write(&upload_file_path, b"rustduck test upload payload")
                .expect("write temp file");
            let local_dir_str = tmp_dir.path().to_string_lossy().to_string();
            let local_file_str = upload_file_path.to_string_lossy().to_string();

            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_left_to_right_dnd"),
                WS_POPUP,
                0,
                0,
                800,
                400,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");
            let _ = ShowWindow(dummy_parent, SW_SHOWNOACTIVATE);

            let host = PlatformHost::new();
            let local_entries = Arc::new(vec![FileEntry {
                name: "upload_me.txt".into(),
                path: local_file_str.clone(),
                kind: FileKind::File,
                size: 512,
                modified_unix: None,
                permissions: None,
            }]);
            let local_rows = Arc::new(build_native_row_models(&local_entries, true, ".."));
            let mut left_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: local_dir_str.clone(),
                bounds_px: (0, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows: local_rows,
                entries: local_entries,
                selected_paths: vec![local_file_str.clone()],
            };

            let remote_entries = Arc::new(vec![FileEntry {
                name: "releases".into(),
                path: "/prod-bucket/releases".into(),
                kind: FileKind::Directory,
                size: 0,
                modified_unix: None,
                permissions: None,
            }]);
            let remote_rows = Arc::new(build_native_row_models(&remote_entries, true, ".."));
            let right_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: false,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: "/prod-bucket".to_string(),
                bounds_px: (400, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows: remote_rows,
                entries: remote_entries,
                selected_paths: Vec::new(),
            };

            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &left_snap);
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &right_snap);
            let _ = host.drain_events();

            let (left_hwnd, right_hwnd) = {
                let guard = host.state.lock().unwrap();
                (
                    HWND(guard.left.hwnd as *mut c_void),
                    HWND(guard.right.hwnd as *mut c_void),
                )
            };
            let left_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(left_hwnd.0 as isize))
                    .cloned()
                    .expect("left PaneDropTarget registered")
            });
            let right_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(right_hwnd.0 as isize))
                    .cloned()
                    .expect("right PaneDropTarget registered")
            });

            // Both panes must have registered OLE IDropTargets on their ListView HWNDs
            assert_eq!(
                RegisterDragDrop(left_hwnd, &left_target)
                    .expect_err("left_hwnd already registered")
                    .code(),
                DRAGDROP_E_ALREADYREGISTERED
            );
            assert_eq!(
                RegisterDragDrop(right_hwnd, &right_target)
                    .expect_err("right_hwnd already registered")
                    .code(),
                DRAGDROP_E_ALREADYREGISTERED
            );

            let local_dobj =
                build_local_shell_data_object(&local_dir_str, std::slice::from_ref(&local_file_str))
                    .expect("build_local_shell_data_object");
            let expected_local_paths = read_hdrop_paths_from_data_object(&local_dobj);
            assert_eq!(expected_local_paths.len(), 1);

            let fgd_calls = Arc::new(AtomicUsize::new(0));
            let fc_calls = Arc::new(AtomicUsize::new(0));
            let raw_remote_dobj = build_remote_data_object(
                vec![FileEntry {
                    name: "app.zip".into(),
                    path: "/prod-bucket/app.zip".into(),
                    kind: FileKind::File,
                    size: 4096,
                    modified_unix: None,
                    permissions: None,
                }],
                None,
            );
            let spy_remote_dobj: IDataObject = SpyRemoteDataObject {
                inner: raw_remote_dobj,
                fgd_calls: Arc::clone(&fgd_calls),
                fc_calls: Arc::clone(&fc_calls),
            }
            .into();

            let pt_left = empty_area_screen(left_hwnd);
            let pt_right_row1 = item_center_screen(right_hwnd, 1);
            let pt_right_empty = empty_area_screen(right_hwnd);

            // 1. Same-pane rejection
            let mut eff = DROPEFFECT_COPY;
            left_target
                .DragEnter(&local_dobj, MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragEnter same-pane");
            assert_eq!(eff, DROPEFFECT_NONE);
            left_target.DragLeave().expect("left DragLeave");

            eff = DROPEFFECT_COPY;
            right_target
                .DragEnter(&spy_remote_dobj, MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right DragEnter same-pane");
            assert_eq!(eff, DROPEFFECT_NONE);
            right_target.DragLeave().expect("right DragLeave");

            // 2. Left -> Right subfolder highlight, DROPDESCRIPTION, DragLeave/row-change cleanup, and Drop
            eff = DROPEFFECT_NONE;
            right_target
                .DragEnter(&local_dobj, MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right DragEnter row 1");
            assert_eq!(eff, DROPEFFECT_COPY);

            eff = DROPEFFECT_NONE;
            right_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right DragOver row 1");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 1, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                LVIS_DROPHILITED.0,
                "hovering row 1 folder must set LVIS_DROPHILITED"
            );
            let desc_row1 = read_test_drop_description(&local_dobj).expect("DROPDESCRIPTION row 1");
            let desc_type = desc_row1.r#type;
            let desc_msg = desc_row1.szMessage;
            let desc_ins = desc_row1.szInsert;
            assert_eq!(desc_type, DROPIMAGE_COPY);
            assert_eq!(
                utf16_slice_to_string(&desc_msg),
                i18n().drag_copy_to_template()
            );
            assert_eq!(utf16_slice_to_string(&desc_ins), "releases");

            // Moving off row 1 to empty area clears LVIS_DROPHILITED and switches label to "prod-bucket"
            right_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_right_empty, &mut eff)
                .expect("right DragOver empty");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 1, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                0,
                "moving off row 1 must clear LVIS_DROPHILITED"
            );
            let desc_empty = read_test_drop_description(&local_dobj).expect("DROPDESCRIPTION empty");
            let desc_empty_ins = desc_empty.szInsert;
            assert_eq!(utf16_slice_to_string(&desc_empty_ins), "prod-bucket");

            // DragLeave clears LVIS_DROPHILITED and resets DROPDESCRIPTION to DROPIMAGE_INVALID
            right_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right DragOver back to row 1");
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 1, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                LVIS_DROPHILITED.0
            );
            right_target.DragLeave().expect("right DragLeave");
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 1, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                0,
                "DragLeave must clear LVIS_DROPHILITED"
            );
            let desc_leave =
                read_test_drop_description(&local_dobj).expect("DROPDESCRIPTION after DragLeave");
            let desc_leave_type = desc_leave.r#type;
            let desc_leave_ins = desc_leave.szInsert;
            assert_eq!(desc_leave_type, DROPIMAGE_INVALID);
            assert_eq!(utf16_slice_to_string(&desc_leave_ins), "");

            // Re-enter over row 1 and Drop
            right_target
                .DragEnter(&local_dobj, MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right DragEnter for Drop");
            assert_eq!(eff, DROPEFFECT_COPY);
            eff = DROPEFFECT_NONE;
            right_target
                .Drop(&local_dobj, MODIFIERKEYS_FLAGS(0), pt_right_row1, &mut eff)
                .expect("right Drop");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 1, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                0,
                "Drop must clear LVIS_DROPHILITED"
            );
            let desc_drop =
                read_test_drop_description(&local_dobj).expect("DROPDESCRIPTION after Drop");
            let desc_drop_type = desc_drop.r#type;
            assert_eq!(desc_drop_type, DROPIMAGE_INVALID);

            assert_eq!(
                host.drain_events(),
                vec![NativePaneEvent::FilesDropped {
                    target_is_local: false,
                    source_paths: expected_local_paths,
                    target_dir_override: Some("/prod-bucket/releases".to_string()),
                }]
            );

            // 3. Right -> Left fast-path drop (0 CFSTR_FILEDESCRIPTORW calls) & virtual drive root guard
            left_snap.current_path = r"C:\Users\Admin".to_string();
            left_snap.entries_revision = 2;
            left_snap.entries = Arc::new(Vec::new());
            left_snap.rows = Arc::new(build_native_row_models(&[], true, ".."));
            left_snap.selected_paths = Vec::new();
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &left_snap);
            let _ = host.drain_events();

            eff = DROPEFFECT_NONE;
            left_target
                .DragEnter(&spy_remote_dobj, MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragEnter remote");
            assert_eq!(eff, DROPEFFECT_COPY);
            left_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragOver remote");
            assert_eq!(eff, DROPEFFECT_COPY);
            left_target
                .Drop(&spy_remote_dobj, MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left Drop remote");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                fgd_calls.load(Ordering::SeqCst),
                0,
                "Right -> Left internal drop must make 0 CFSTR_FILEDESCRIPTORW calls"
            );
            assert_eq!(
                fc_calls.load(Ordering::SeqCst),
                0,
                "Right -> Left internal drop must make 0 CFSTR_FILECONTENTS calls"
            );
            assert_eq!(
                host.drain_events(),
                vec![NativePaneEvent::FilesDropped {
                    target_is_local: true,
                    source_paths: vec!["/prod-bucket/app.zip".to_string()],
                    target_dir_override: Some(r"C:\Users\Admin".to_string()),
                }]
            );

            // Virtual drive root "/" rejects drop on empty space
            left_snap.current_path = "/".to_string();
            left_snap.has_parent = false;
            left_snap.entries_revision = 3;
            left_snap.rows = Arc::new(Vec::new());
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &left_snap);
            eff = DROPEFFECT_COPY;
            left_target
                .DragEnter(&spy_remote_dobj, MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragEnter virtual root");
            assert_eq!(eff, DROPEFFECT_NONE);
            left_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragOver virtual root");
            assert_eq!(eff, DROPEFFECT_NONE);
            let desc_vroot =
                read_test_drop_description(&spy_remote_dobj).expect("DROPDESCRIPTION at /");
            let desc_vroot_type = desc_vroot.r#type;
            assert_eq!(desc_vroot_type, DROPIMAGE_INVALID);
            left_target.DragLeave().expect("left DragLeave virtual root");
            assert_eq!(fgd_calls.load(Ordering::SeqCst), 0);

            drop(left_target);
            drop(right_target);
            host.teardown();
            let _ = DestroyWindow(dummy_parent);
        }
    }

    #[test]
    fn test_in_drag_loop_guard_prevents_sync_pane_from_resetting_listview_mid_drag() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use super::super::build_native_row_models;
        use crate::models::FileKind;
        use windows::Win32::UI::Controls::LVM_GETITEMCOUNT;

        let make_entries = |count: usize| -> Arc<Vec<FileEntry>> {
            Arc::new(
                (0..count)
                    .map(|i| FileEntry {
                        name: format!("file_{i}.txt"),
                        path: format!(r"C:\work\file_{i}.txt"),
                        kind: FileKind::File,
                        size: 64,
                        modified_unix: None,
                        permissions: None,
                    })
                    .collect(),
            )
        };

        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_in_drag_loop"),
                WS_POPUP,
                0,
                0,
                400,
                300,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");

            let host = PlatformHost::new();
            let entries2 = make_entries(2);
            let rows2 = Arc::new(build_native_row_models(&entries2, false, ".."));
            let snap2 = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: r"C:\work".to_string(),
                bounds_px: (0, 0, 360, 260),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: false,
                entries_revision: 1,
                rows: rows2,
                entries: entries2,
                selected_paths: Vec::new(),
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap2);
            let left_hwnd = HWND(host.state.lock().unwrap().left.hwnd as *mut c_void);
            assert_eq!(send_msg(left_hwnd, LVM_GETITEMCOUNT, 0, 0).0, 2);

            let entries5 = make_entries(5);
            let rows5 = Arc::new(build_native_row_models(&entries5, false, ".."));
            let snap5 = NativePaneSnapshot {
                entries_revision: 2,
                rows: rows5,
                entries: entries5,
                ..snap2
            };

            host.in_drag_loop.store(true, Ordering::SeqCst);
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap5);
            assert_eq!(
                send_msg(left_hwnd, LVM_GETITEMCOUNT, 0, 0).0,
                2,
                "sync_pane_for_parent_hwnd must not mutate ListView while in_drag_loop is true"
            );

            host.in_drag_loop.store(false, Ordering::SeqCst);
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap5);
            assert_eq!(
                send_msg(left_hwnd, LVM_GETITEMCOUNT, 0, 0).0,
                5,
                "sync_pane_for_parent_hwnd must apply normally once in_drag_loop clears"
            );

            host.teardown();
            let _ = DestroyWindow(dummy_parent);
        }
    }

    #[test]
    fn test_prepare_pane_drag_syncs_unselected_row_cleanly_and_flag_guard_resets_on_unwind() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use super::super::build_native_row_models;
        use crate::models::FileKind;
        use windows::Win32::UI::Controls::LVM_GETITEMSTATE;

        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_prepare_drag"),
                WS_POPUP,
                0,
                0,
                400,
                300,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");

            let host = PlatformHost::new();
            let entries = Arc::new(vec![
                FileEntry {
                    name: "a.txt".into(),
                    path: r"C:\work\a.txt".into(),
                    kind: FileKind::File,
                    size: 10,
                    modified_unix: None,
                    permissions: None,
                },
                FileEntry {
                    name: "b.txt".into(),
                    path: r"C:\work\b.txt".into(),
                    kind: FileKind::File,
                    size: 20,
                    modified_unix: None,
                    permissions: None,
                },
            ]);
            let rows = Arc::new(build_native_row_models(&entries, true, ".."));
            let snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: r"C:\work".to_string(),
                bounds_px: (0, 0, 360, 260),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows,
                entries,
                selected_paths: vec![r"C:\work\a.txt".to_string()],
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &snap);
            let _ = host.drain_events();
            let left_hwnd = HWND(host.state.lock().unwrap().left.hwnd as *mut c_void);

            // Dragging unselected row 2 ("b.txt") while row 1 ("a.txt") was selected
            let prepared = prepare_pane_drag(
                &host.state,
                &host.suppress_selection_events,
                left_hwnd,
                true,
                2,
            )
            .expect("prepare_pane_drag on unselected row 2");
            assert_eq!(prepared.source_paths, vec![r"C:\work\b.txt".to_string()]);
            assert_eq!(
                send_msg(left_hwnd, LVM_GETITEMSTATE, 1, LVIS_SELECTED.0 as isize).0 as u32
                    & LVIS_SELECTED.0,
                0,
                "previous selection on row 1 must be cleared"
            );
            assert_eq!(
                send_msg(left_hwnd, LVM_GETITEMSTATE, 2, LVIS_SELECTED.0 as isize).0 as u32
                    & LVIS_SELECTED.0,
                LVIS_SELECTED.0,
                "dragged row 2 must become selected in ListView"
            );
            assert_eq!(
                host.drain_events(),
                vec![NativePaneEvent::SelectionChanged {
                    is_local: true,
                    selected_paths: vec![r"C:\work\b.txt".to_string()],
                }],
                "must emit exactly one clean SelectionChanged event without empty intermediate chatter"
            );

            // AtomicFlagGuard resets in_drag_loop even on early return / panic unwind
            {
                let _guard =
                    AtomicFlagGuard::acquire(&host.in_drag_loop).expect("first acquire succeeds");
                assert!(host.in_drag_loop.load(Ordering::SeqCst));
                assert!(
                    AtomicFlagGuard::acquire(&host.in_drag_loop).is_none(),
                    "re-entrant acquire while active must fail"
                );
            }
            assert!(!host.in_drag_loop.load(Ordering::SeqCst));

            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = AtomicFlagGuard::acquire(&host.in_drag_loop).unwrap();
                assert!(host.in_drag_loop.load(Ordering::SeqCst));
                panic!("simulated early failure");
            }));
            assert!(
                !host.in_drag_loop.load(Ordering::SeqCst),
                "AtomicFlagGuard must reset in_drag_loop even on panic unwind"
            );

            host.teardown();
            let _ = DestroyWindow(dummy_parent);
        }
    }

    #[test]
    fn test_atomic_flag_guard_owns_arc_and_resets_after_original_container_dropped() {
        struct Container {
            flag: Arc<AtomicBool>,
        }

        let observed_flag = Arc::new(AtomicBool::new(false));
        let container = Box::new(Container {
            flag: Arc::clone(&observed_flag),
        });
        let guard = AtomicFlagGuard::acquire(&container.flag).expect("acquire succeeds");
        assert!(observed_flag.load(Ordering::SeqCst));
        assert!(
            AtomicFlagGuard::acquire(&observed_flag).is_none(),
            "re-entrant acquire while active must fail"
        );

        // Drop the original container while the guard is still alive (simulating teardown mid-modal loop)
        drop(container);
        assert!(observed_flag.load(Ordering::SeqCst));

        // Dropping the guard must still safely reset the flag to false without UAF
        drop(guard);
        assert!(!observed_flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_external_shell_drop_and_s3_bucket_root_policy() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use super::super::build_native_row_models;
        use super::super::windows_dnd::{
            build_raw_shell_data_object, read_hdrop_paths_from_data_object,
        };
        use crate::models::FileKind;
        use windows::Win32::Foundation::POINTL;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE};
        use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
        use windows::Win32::UI::Controls::{
            LVIR_BOUNDS, LVIS_DROPHILITED, LVM_GETITEMRECT, LVM_GETITEMSTATE,
        };
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

        unsafe {
            let tmp_dir = tempfile::tempdir().expect("tempdir");
            let ext_file = tmp_dir.path().join("external_doc.pdf");
            std::fs::write(&ext_file, b"external shell payload").expect("write temp file");
            let dir_str = tmp_dir.path().to_string_lossy().to_string();
            let file_str = ext_file.to_string_lossy().to_string();

            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_external_s3_root"),
                WS_POPUP,
                0,
                0,
                800,
                400,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");
            let _ = ShowWindow(dummy_parent, SW_SHOWNOACTIVATE);

            let host = PlatformHost::new();
            let left_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: r"C:\Users\Admin".to_string(),
                bounds_px: (0, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows: Arc::new(build_native_row_models(&[], true, "..")),
                entries: Arc::new(Vec::new()),
                selected_paths: Vec::new(),
            };
            let bucket_entries = Arc::new(vec![FileEntry {
                name: "prod-bucket".into(),
                path: "/prod-bucket".into(),
                kind: FileKind::Bucket,
                size: 0,
                modified_unix: None,
                permissions: None,
            }]);
            let right_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: false,
                remote_protocol: Some(ProtocolKind::S3),
                remote_drag_ctx: None,
                current_path: "/".to_string(),
                bounds_px: (400, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: false,
                entries_revision: 1,
                rows: Arc::new(build_native_row_models(&bucket_entries, false, "..")),
                entries: bucket_entries,
                selected_paths: Vec::new(),
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &left_snap);
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &right_snap);
            let _ = host.drain_events();

            let (left_hwnd, right_hwnd) = {
                let guard = host.state.lock().unwrap();
                (
                    HWND(guard.left.hwnd as *mut c_void),
                    HWND(guard.right.hwnd as *mut c_void),
                )
            };
            let left_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(left_hwnd.0 as isize))
                    .cloned()
                    .expect("left drop_target")
            });
            let right_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(right_hwnd.0 as isize))
                    .cloned()
                    .expect("right drop_target")
            });

            let ext_dobj = build_raw_shell_data_object(&dir_str, std::slice::from_ref(&file_str))
                .expect("raw shell data object");
            let expected_paths = read_hdrop_paths_from_data_object(&ext_dobj);
            assert_eq!(expected_paths.len(), 1);

            let mut left_rc = RECT::default();
            let _ = GetClientRect(left_hwnd, &mut left_rc);
            let mut left_pt = POINT {
                x: (left_rc.left + left_rc.right) / 2,
                y: (left_rc.bottom - 12).max(left_rc.top + 80),
            };
            let _ = ClientToScreen(left_hwnd, &mut left_pt);
            let pt_left = POINTL {
                x: left_pt.x,
                y: left_pt.y,
            };

            // External Explorer drag onto Local pane must be rejected
            let mut eff = DROPEFFECT_COPY;
            left_target
                .DragEnter(&ext_dobj, MODIFIERKEYS_FLAGS(0), pt_left, &mut eff)
                .expect("left DragEnter external");
            assert_eq!(eff, DROPEFFECT_NONE);
            left_target.DragLeave().expect("left DragLeave external");

            // External Explorer drag onto S3 all-buckets root: empty space rejected, bucket row accepted + highlighted
            let mut right_rc = RECT::default();
            let _ = GetClientRect(right_hwnd, &mut right_rc);
            let mut right_empty_pt = POINT {
                x: (right_rc.left + right_rc.right) / 2,
                y: (right_rc.bottom - 12).max(right_rc.top + 80),
            };
            let _ = ClientToScreen(right_hwnd, &mut right_empty_pt);
            let pt_right_empty = POINTL {
                x: right_empty_pt.x,
                y: right_empty_pt.y,
            };

            let mut bucket_rc = RECT {
                left: LVIR_BOUNDS as i32,
                ..Default::default()
            };
            let _ = send_msg(
                right_hwnd,
                LVM_GETITEMRECT,
                0,
                &mut bucket_rc as *mut _ as isize,
            );
            let mut bucket_pt = POINT {
                x: (bucket_rc.left + bucket_rc.right) / 2,
                y: (bucket_rc.top + bucket_rc.bottom) / 2,
            };
            let _ = ClientToScreen(right_hwnd, &mut bucket_pt);
            let pt_right_bucket = POINTL {
                x: bucket_pt.x,
                y: bucket_pt.y,
            };

            eff = DROPEFFECT_COPY;
            right_target
                .DragEnter(&ext_dobj, MODIFIERKEYS_FLAGS(0), pt_right_empty, &mut eff)
                .expect("right DragEnter empty at S3 root");
            assert_eq!(eff, DROPEFFECT_NONE);

            right_target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt_right_bucket, &mut eff)
                .expect("right DragOver bucket row");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 0, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                LVIS_DROPHILITED.0
            );

            right_target
                .Drop(&ext_dobj, MODIFIERKEYS_FLAGS(0), pt_right_bucket, &mut eff)
                .expect("right Drop onto bucket row");
            assert_eq!(eff, DROPEFFECT_COPY);
            assert_eq!(
                send_msg(right_hwnd, LVM_GETITEMSTATE, 0, LVIS_DROPHILITED.0 as isize).0 as u32
                    & LVIS_DROPHILITED.0,
                0
            );
            assert_eq!(
                host.drain_events(),
                vec![NativePaneEvent::FilesDropped {
                    target_is_local: false,
                    source_paths: expected_paths,
                    target_dir_override: Some("/prod-bucket".to_string()),
                }]
            );

            drop(left_target);
            drop(right_target);
            host.teardown();
            let _ = DestroyWindow(dummy_parent);
        }
    }

    #[test]
    fn test_modified_column_width_fits_timestamp() {
        assert!(
            MODIFIED_COLUMN_WIDTH_PX >= 170,
            "Modified column default width ({MODIFIED_COLUMN_WIDTH_PX}px) must be wide enough for YYYY-MM-DD HH:mm timestamps"
        );
    }

    #[test]
    fn test_windows_copy_url_hmenu_builds_s3_submenu_and_disables_presign_on_mixed_selection() {
        use super::super::build_copy_url_menu_spec;
        use crate::i18n::I18n;
        use crate::models::{FileKind, ProtocolKind};
        use crate::services::preferences::AppLanguage;
        use crate::storage::RemoteUrlKind;

        let t = I18n::new(AppLanguage::EnUs);
        let file = FileEntry {
            name: "report.pdf".into(),
            path: "/bucket/report.pdf".into(),
            kind: FileKind::File,
            size: 1024,
            modified_unix: None,
            permissions: None,
        };
        let dir = FileEntry {
            name: "docs".into(),
            path: "/bucket/docs".into(),
            kind: FileKind::Directory,
            size: 0,
            modified_unix: None,
            permissions: None,
        };

        unsafe {
            // S3 single file: cascading submenu with 7 items (HTTP, S3Uri, separator, 4 presign durations), all enabled
            let s3_file_spec = build_copy_url_menu_spec(ProtocolKind::S3, &[&file], t);
            let hmenu = CreatePopupMenu().expect("CreatePopupMenu for S3 file");
            let mut url_cmds: Vec<(u32, RemoteUrlKind)> = Vec::new();
            append_copy_url_menu_items(hmenu, &s3_file_spec, &mut url_cmds);
            assert_eq!(url_cmds.len(), 6);

            let sub = GetSubMenu(hmenu, 0);
            assert!(!sub.0.is_null(), "S3 Copy URL must attach a child submenu");
            assert_eq!(GetMenuItemCount(Some(sub)), 7);

            let presign_state = GetMenuState(sub, 3, MF_BYPOSITION);
            assert_ne!(presign_state, u32::MAX);
            assert_eq!(
                presign_state & MF_GRAYED.0,
                0,
                "presigned item must be enabled when only files are selected"
            );
            let _ = DestroyMenu(hmenu);

            // S3 mixed [File, Directory]: HTTP/S3Uri enabled, presigned items grayed
            let s3_mixed_spec = build_copy_url_menu_spec(ProtocolKind::S3, &[&file, &dir], t);
            let hmenu = CreatePopupMenu().expect("CreatePopupMenu for S3 mixed");
            let mut url_cmds = Vec::new();
            append_copy_url_menu_items(hmenu, &s3_mixed_spec, &mut url_cmds);
            assert_eq!(url_cmds.len(), 6);

            let sub = GetSubMenu(hmenu, 0);
            assert!(!sub.0.is_null());
            assert_eq!(GetMenuItemCount(Some(sub)), 7);
            let http_state = GetMenuState(sub, 0, MF_BYPOSITION);
            let presign_state = GetMenuState(sub, 3, MF_BYPOSITION);
            assert_ne!(http_state, u32::MAX);
            assert_ne!(presign_state, u32::MAX);
            assert_eq!(
                http_state & MF_GRAYED.0,
                0,
                "S3Http must stay enabled for mixed selection"
            );
            assert_ne!(
                presign_state & MF_GRAYED.0,
                0,
                "S3Presigned must be MF_GRAYED when selection includes a directory"
            );
            let _ = DestroyMenu(hmenu);

            // WebDAV single file: flat menu item (no submenu) with RemoteUrlKind::Default
            let webdav_spec = build_copy_url_menu_spec(ProtocolKind::WebDav, &[&file], t);
            let hmenu = CreatePopupMenu().expect("CreatePopupMenu for WebDAV");
            let mut url_cmds = Vec::new();
            append_copy_url_menu_items(hmenu, &webdav_spec, &mut url_cmds);
            assert_eq!(url_cmds.len(), 1);
            assert_eq!(url_cmds[0].1, RemoteUrlKind::Default);
            assert!(
                GetSubMenu(hmenu, 0).0.is_null(),
                "WebDAV Copy URL must render as a flat item, not a submenu"
            );
            assert_eq!(GetMenuItemCount(Some(hmenu)), 1);
            let _ = DestroyMenu(hmenu);
        }
    }

    #[test]
    fn test_pane_drop_target_toggles_drop_description_flags_for_internal_and_external_drags() {
        let _dnd_lock = super::super::windows_dnd::lock_shell_drag_drop_helper_for_test();
        use super::super::build_native_row_models;
        use super::super::windows_dnd::{
            attach_system_drag_image, build_local_shell_data_object, build_raw_shell_data_object,
            build_remote_data_object, cf_disable_drag_text, cf_drag_source_helper_flags,
            cf_drop_description,
        };
        use crate::models::FileKind;
        use std::mem::ManuallyDrop;
        use windows::Win32::Foundation::POINTL;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::System::Com::{
            DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
        };
        use windows::Win32::System::Memory::{
            GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
        };
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE, ReleaseStgMedium};
        use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
        use windows::Win32::UI::Shell::{
            DROPDESCRIPTION, DROPIMAGE_COPY, DROPIMAGE_INVALID, DSH_ALLOWDROPDESCRIPTIONTEXT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};

        unsafe fn read_u32_fmt(dobj: &IDataObject, cf: u16) -> Option<u32> {
            let fmt = FORMATETC {
                cfFormat: cf,
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut med = unsafe { dobj.GetData(&fmt).ok()? };
            let hg = unsafe { med.u.hGlobal };
            let out = if hg.is_invalid() || unsafe { GlobalSize(hg) } < 4 {
                None
            } else {
                let ptr = unsafe { GlobalLock(hg) } as *const u8;
                let v = if ptr.is_null() {
                    None
                } else {
                    let raw = unsafe { std::slice::from_raw_parts(ptr, 4) };
                    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
                };
                let _ = unsafe { GlobalUnlock(hg) };
                v
            };
            unsafe {
                ReleaseStgMedium(&mut med);
            }
            out
        }

        unsafe fn write_u32_fmt(dobj: &IDataObject, cf: u16, val: u32) {
            let hg = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 4).expect("GlobalAlloc") };
            let ptr = unsafe { GlobalLock(hg) } as *mut u8;
            unsafe {
                std::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), ptr, 4);
                let _ = GlobalUnlock(hg);
            }
            let fmt = FORMATETC {
                cfFormat: cf,
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let med = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hg },
                pUnkForRelease: ManuallyDrop::new(None),
            };
            unsafe {
                dobj.SetData(&fmt, &med, true).expect("SetData u32");
            }
        }

        unsafe fn read_drop_desc_type(dobj: &IDataObject) -> Option<windows::Win32::UI::Shell::DROPIMAGETYPE> {
            let fmt = FORMATETC {
                cfFormat: cf_drop_description(),
                ptd: null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut med = unsafe { dobj.GetData(&fmt).ok()? };
            let hg = unsafe { med.u.hGlobal };
            assert!(unsafe { GlobalSize(hg) } >= size_of::<DROPDESCRIPTION>());
            let ptr = unsafe { GlobalLock(hg) } as *const DROPDESCRIPTION;
            let desc = unsafe { std::ptr::read_unaligned(ptr) };
            unsafe {
                let _ = GlobalUnlock(hg);
                ReleaseStgMedium(&mut med);
            }
            Some(desc.r#type)
        }

        unsafe {
            let tmp_dir = tempfile::tempdir().expect("tempdir");
            let local_file = tmp_dir.path().join("sample.txt");
            std::fs::write(&local_file, b"hello").expect("write temp file");
            let dir_str = tmp_dir.path().to_string_lossy().to_string();
            let file_str = local_file.to_string_lossy().to_string();

            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let dummy_parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("rustduck_test_tooltip_flag_toggle"),
                WS_POPUP,
                0,
                0,
                800,
                400,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("dummy parent HWND");
            let _ = ShowWindow(dummy_parent, SW_SHOWNOACTIVATE);

            let host = PlatformHost::new();
            let left_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: true,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: dir_str.clone(),
                bounds_px: (0, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows: Arc::new(build_native_row_models(&[], true, "..")),
                entries: Arc::new(Vec::new()),
                selected_paths: Vec::new(),
            };
            let right_snap = NativePaneSnapshot {
                tab_idx: 0,
                is_local: false,
                remote_protocol: None,
                remote_drag_ctx: None,
                current_path: "/srv/uploads".to_string(),
                bounds_px: (400, 0, 380, 360),
                scale_factor: 1.0,
                visible: true,
                is_dark: true,
                sort_col: SortColumn::Name,
                sort_ascending: true,
                has_parent: true,
                entries_revision: 1,
                rows: Arc::new(build_native_row_models(&[], true, "..")),
                entries: Arc::new(Vec::new()),
                selected_paths: Vec::new(),
            };
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &left_snap);
            host.sync_pane_for_parent_hwnd(dummy_parent.0 as isize, &right_snap);

            let (left_hwnd, right_hwnd) = {
                let guard = host.state.lock().unwrap();
                (
                    HWND(guard.left.hwnd as *mut c_void),
                    HWND(guard.right.hwnd as *mut c_void),
                )
            };
            let left_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(left_hwnd.0 as isize))
                    .cloned()
                    .expect("left drop target")
            });
            let right_target = REGISTERED_DROP_TARGETS.with(|map| {
                map.borrow()
                    .get(&(right_hwnd.0 as isize))
                    .cloned()
                    .expect("right drop target")
            });

            struct DropTestCleanup {
                left: IDropTarget,
                right: IDropTarget,
                host: PlatformHost,
                parent: HWND,
            }
            impl Drop for DropTestCleanup {
                fn drop(&mut self) {
                    unsafe {
                        let _ = self.left.DragLeave();
                        let _ = self.right.DragLeave();
                        self.host.teardown();
                        let _ = DestroyWindow(self.parent);
                    }
                }
            }
            let _cleanup = DropTestCleanup {
                left: left_target.clone(),
                right: right_target.clone(),
                host,
                parent: dummy_parent,
            };

            let center_screen = |hwnd: HWND| -> POINTL {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let mut pt = POINT {
                    x: (rc.left + rc.right) / 2,
                    y: (rc.top + rc.bottom) / 2,
                };
                let _ = ClientToScreen(hwnd, &mut pt);
                POINTL { x: pt.x, y: pt.y }
            };
            let pt_left = center_screen(left_hwnd);
            let pt_right = center_screen(right_hwnd);

            let local_dobj =
                build_local_shell_data_object(&dir_str, std::slice::from_ref(&file_str))
                    .expect("local dobj");
            attach_system_drag_image(
                HWND::default(),
                POINT { x: 10, y: 10 },
                &local_dobj,
                0,
                0,
                "sample.txt",
                1,
                0,
            );

            let remote_dobj = build_remote_data_object(
                vec![FileEntry {
                    name: "remote.bin".into(),
                    path: "/srv/uploads/remote.bin".into(),
                    kind: FileKind::File,
                    size: 64,
                    modified_unix: None,
                    permissions: None,
                }],
                None,
            );
            attach_system_drag_image(
                HWND::default(),
                POINT { x: 10, y: 10 },
                &remote_dobj,
                0,
                0,
                "remote.bin",
                1,
                0,
            );

            // Verify both Left->Right->Explorer->Right and Right->Left->Explorer->Left lifecycles
            for (label, dobj, src_target, src_pt, dst_target, dst_pt) in [
                ("left_drag", &local_dobj, &left_target, pt_left, &right_target, pt_right),
                ("right_drag", &remote_dobj, &right_target, pt_right, &left_target, pt_left),
            ] {
                // 1. Source pane rejects same-pane drop and keeps external drop text disabled
                let mut eff = DROPEFFECT_COPY;
                src_target
                    .DragEnter(dobj, MODIFIERKEYS_FLAGS(0), src_pt, &mut eff)
                    .expect("src DragEnter");
                assert_eq!(eff, DROPEFFECT_NONE);
                assert_eq!(
                    read_u32_fmt(dobj, cf_drag_source_helper_flags()).unwrap_or(0),
                    0,
                    "{label}: rejected source pane must keep DragSourceHelperFlags == 0"
                );
                assert_eq!(
                    read_u32_fmt(dobj, cf_disable_drag_text()),
                    Some(1),
                    "{label}: rejected source pane must set DisableDragText == 1"
                );
                src_target.DragLeave().expect("src DragLeave");

                // 2. Opposite pane accepts drop and enables in-process DROPDESCRIPTION text
                eff = DROPEFFECT_NONE;
                dst_target
                    .DragEnter(dobj, MODIFIERKEYS_FLAGS(0), dst_pt, &mut eff)
                    .expect("dst DragEnter");
                assert_eq!(eff, DROPEFFECT_COPY);
                assert_eq!(
                    read_u32_fmt(dobj, cf_drag_source_helper_flags()),
                    Some(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32),
                    "{label}: accepted opposite pane must enable DSH_ALLOWDROPDESCRIPTIONTEXT"
                );
                assert_eq!(
                    read_u32_fmt(dobj, cf_disable_drag_text()),
                    Some(0),
                    "{label}: accepted opposite pane must clear DisableDragText to 0"
                );
                assert_eq!(read_drop_desc_type(dobj), Some(DROPIMAGE_COPY));

                // 3. DragLeave toward external Windows Explorer disables text flags to prevent Explorer black block
                dst_target.DragLeave().expect("dst DragLeave to Explorer");
                assert_eq!(
                    read_u32_fmt(dobj, cf_drag_source_helper_flags()),
                    Some(0),
                    "{label}: DragLeave must clear DragSourceHelperFlags to 0 before Explorer takes over"
                );
                assert_eq!(
                    read_u32_fmt(dobj, cf_disable_drag_text()),
                    Some(1),
                    "{label}: DragLeave must set DisableDragText == 1 before Explorer takes over"
                );
                assert_eq!(read_drop_desc_type(dobj), Some(DROPIMAGE_INVALID));

                // 4. Round-trip back from Explorer into opposite pane re-enables Copy to xx tooltip
                eff = DROPEFFECT_NONE;
                dst_target
                    .DragEnter(dobj, MODIFIERKEYS_FLAGS(0), dst_pt, &mut eff)
                    .expect("dst DragEnter round-trip");
                assert_eq!(eff, DROPEFFECT_COPY);
                assert_eq!(
                    read_u32_fmt(dobj, cf_drag_source_helper_flags()),
                    Some(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32),
                    "{label}: returning from Explorer into Rustduck must re-enable DSH_ALLOWDROPDESCRIPTIONTEXT"
                );
                assert_eq!(
                    read_u32_fmt(dobj, cf_disable_drag_text()),
                    Some(0),
                    "{label}: returning from Explorer into Rustduck must clear DisableDragText to 0"
                );
                assert_eq!(read_drop_desc_type(dobj), Some(DROPIMAGE_COPY));
                dst_target.DragLeave().expect("dst DragLeave final");
            }

            // 5. External Explorer drag into Right pane and back out must NOT clobber Explorer's DragSourceHelperFlags
            let ext_dobj =
                build_raw_shell_data_object(&dir_str, std::slice::from_ref(&file_str))
                    .expect("external shell dobj");
            write_u32_fmt(
                &ext_dobj,
                cf_drag_source_helper_flags(),
                DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32,
            );
            let mut eff = DROPEFFECT_NONE;
            right_target
                .DragEnter(&ext_dobj, MODIFIERKEYS_FLAGS(0), pt_right, &mut eff)
                .expect("right DragEnter external");
            assert_eq!(eff, DROPEFFECT_COPY);
            right_target.DragLeave().expect("right DragLeave external");
            assert_eq!(
                read_u32_fmt(&ext_dobj, cf_drag_source_helper_flags()),
                Some(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32),
                "external Explorer drag must retain its original DragSourceHelperFlags on DragLeave"
            );
            assert_ne!(
                read_u32_fmt(&ext_dobj, cf_disable_drag_text()),
                Some(1),
                "external Explorer drag must not have DisableDragText forced to 1 on DragLeave"
            );

            drop(left_target);
            drop(right_target);
            drop(_cleanup);
        }
    }
}
