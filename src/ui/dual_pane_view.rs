use crate::i18n::i18n;
use crate::models::{format_bytes, FileEntry, FileKind};
use crate::ui::file_pane::{
    parent_local_or_remote, split_breadcrumb_segments, SortColumn,
};
use crate::ui::native_file_list::{
    compute_pane_visibility, sanitize_pane_bounds_px, NativeFileListHost, NativePaneSnapshot,
    NativeRowViewModel, RemoteDragContext,
};
use crate::ui::{
    accent_blue, accent_red, bg_canvas, bg_elevated, bg_panel, border_subtle, is_dark_theme,
    protocol_icon_element, text_muted, text_primary,
    workspace::{
        PaneActivityKind, PaneActivityView, RustduckWorkspace, should_hide_native_file_lists,
    },
    PROTOCOL_ICON_XS,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::*, px, relative, AnyElement, App, Bounds, Context, Element, ElementId, Entity,
    GlobalElementId, InspectorElementId, LayoutId, Pixels, Style, Window,
};
use std::sync::Arc;

const DUAL_PANE_MIN_WIDTH_PX: f32 = 180.0;
const DUAL_PANE_MAX_WIDTH_PX: f32 = 16_384.0;

pub fn render_dual_pane_view(
    tab_idx: usize,
    ws: &RustduckWorkspace,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let left_pane = render_single_pane(tab_idx, true, ws, cx);
    let right_pane = render_single_pane(tab_idx, false, ws, cx);

    div()
        .size_full()
        .bg(bg_canvas())
        .min_h_0()
        .overflow_hidden()
        .child(
            h_resizable(("transmit-dual-pane-split", tab_idx))
                .child(
                    resizable_panel()
                        .size_range(px(DUAL_PANE_MIN_WIDTH_PX)..px(DUAL_PANE_MAX_WIDTH_PX))
                        .child(left_pane),
                )
                .child(
                    resizable_panel()
                        .size_range(px(DUAL_PANE_MIN_WIDTH_PX)..px(DUAL_PANE_MAX_WIDTH_PX))
                        .child(right_pane),
                ),
        )
        .into_any_element()
}

fn render_single_pane(
    tab_idx: usize,
    is_local: bool,
    ws: &RustduckWorkspace,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let tab = &ws.tabs[tab_idx];
    let current_path = if is_local {
        &tab.local_path
    } else {
        &tab.remote_path
    };
    let filter_input = if is_local {
        &tab.local_filter_input
    } else {
        &tab.remote_filter_input
    };
    let path_input = if is_local {
        &tab.local_path_input
    } else {
        &tab.remote_path_input
    };
    let is_editing_path = if is_local {
        tab.local_path_editing
    } else {
        tab.remote_path_editing
    };
    let (entries, rows, (dir_count, file_count, total_bytes), entries_revision, selected_paths) =
        if is_local {
            (
                Arc::clone(&tab.cached_local_visible),
                Arc::clone(&tab.cached_local_rows),
                tab.cached_local_summary,
                tab.local_entries_revision,
                tab.selected_local_paths.clone(),
            )
        } else {
            (
                Arc::clone(&tab.cached_remote_visible),
                Arc::clone(&tab.cached_remote_rows),
                tab.cached_remote_summary,
                tab.remote_entries_revision,
                tab.selected_remote_paths.clone(),
            )
        };

    let selected_entries = ws.selected_entries(tab_idx, is_local);
    let breadcrumbs = split_breadcrumb_segments(current_path, is_local);
    let has_parent = parent_local_or_remote(current_path, is_local).is_some();
    let activity = tab.active_pane_activity(is_local, i18n());
    let is_listing = tab.listing(is_local).is_some_and(|l| l.revealed);
    let is_delete_active = tab.delete_op(is_local).is_some();
    let is_delete_revealed = tab.delete_op(is_local).is_some_and(|d| d.revealed);

    let action_header = render_pane_action_header(
        tab_idx,
        is_local,
        &tab.title,
        tab.form.protocol,
        tab.show_hidden,
        filter_input,
        &selected_entries,
        is_listing,
        is_delete_active,
        is_delete_revealed,
        cx,
    );
    let breadcrumb_bar = render_pane_breadcrumb_bar(
        tab_idx,
        is_local,
        is_editing_path,
        path_input,
        breadcrumbs,
        activity,
        cx,
    );
    let reconnect_banner = if !is_local
        && (tab.remote_error_banner.is_some() || tab.is_reconnecting_remote)
    {
        Some(render_remote_reconnect_banner(
            tab_idx,
            tab.remote_error_banner.as_deref(),
            tab.is_reconnecting_remote,
            cx,
        ))
    } else {
        None
    };
    let file_table = render_pane_file_table(
        tab_idx,
        is_local,
        ws,
        current_path.clone(),
        has_parent,
        entries_revision,
        rows,
        entries,
        selected_paths,
        cx,
    );
    let footer = render_pane_footer(
        dir_count,
        file_count,
        total_bytes,
        selected_entries.len(),
        selected_entries.first().map(|e| e.name.as_str()),
    );

    v_flex()
        .size_full()
        .bg(bg_canvas())
        .child(action_header)
        .child(breadcrumb_bar)
        .when_some(reconnect_banner, |el, banner| el.child(banner))
        .child(file_table)
        .child(footer)
        .into_any_element()
}

fn render_remote_reconnect_banner(
    tab_idx: usize,
    error_text: Option<&str>,
    is_reconnecting: bool,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let t = i18n();
    let fg_color = if is_reconnecting {
        accent_blue()
    } else {
        accent_red()
    };
    let message = if is_reconnecting {
        t.msg_reconnecting_remote()
    } else {
        t.msg_remote_conn_lost(error_text.unwrap_or_default())
    };

    h_flex()
        .w_full()
        .px_3()
        .py_1p5()
        .gap_2()
        .bg(bg_elevated())
        .border_b_1()
        .border_color(fg_color)
        .justify_between()
        .items_center()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .items_center()
                .overflow_hidden()
                .child(
                    Icon::new(if is_reconnecting {
                        IconName::RefreshCw
                    } else {
                        IconName::Unplug
                    })
                    .xsmall()
                    .text_color(fg_color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(fg_color)
                        .child(message),
                ),
        )
        .child(
            h_flex()
                .gap_1p5()
                .flex_shrink_0()
                .items_center()
                .child(
                    Button::new(("reconnect-remote-btn", tab_idx))
                        .xsmall()
                        .primary()
                        .icon(IconName::RefreshCw)
                        .loading(is_reconnecting)
                        .label(t.reconnect_now_btn(is_reconnecting))
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.reconnect_remote_session(tab_idx, window, cx);
                        })),
                )
                .when(!is_reconnecting, |row| {
                    row.child(
                        Button::new(("dismiss-remote-err-btn", tab_idx))
                            .xsmall()
                            .ghost()
                            .compact()
                            .icon(IconName::X)
                            .tooltip(t.cancel_btn())
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                this.dismiss_remote_error_banner(tab_idx, cx);
                            })),
                    )
                }),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_pane_action_header(
    tab_idx: usize,
    is_local: bool,
    tab_title: &str,
    protocol: crate::models::ProtocolKind,
    show_hidden: bool,
    filter_input: &Entity<InputState>,
    selected_entries: &[FileEntry],
    is_listing: bool,
    is_delete_active: bool,
    is_delete_revealed: bool,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let t = i18n();
    let side_prefix = if is_local { "local" } else { "remote" };
    let (pane_icon, pane_title) = if is_local {
        (
            Icon::new(IconName::Laptop)
                .xsmall()
                .text_color(accent_blue())
                .into_any_element(),
            t.local_pane_title().to_string(),
        )
    } else {
        (
            protocol_icon_element(protocol, PROTOCOL_ICON_XS),
            t.remote_pane_title(tab_title),
        )
    };

    let can_transfer = selected_entries
        .iter()
        .any(|e| !matches!(e.kind, FileKind::Bucket));
    let single_for_rename = if selected_entries.len() == 1
        && !matches!(selected_entries[0].kind, FileKind::Bucket)
    {
        Some(selected_entries[0].clone())
    } else {
        None
    };
    let can_delete = can_transfer;

    h_flex()
        .w_full()
        .h(px(38.0))
        .px_3()
        .gap_2()
        .bg(bg_panel())
        .border_b_1()
        .border_color(border_subtle())
        .justify_between()
        .items_center()
        .child(
            h_flex()
                .min_w_0()
                .gap_1()
                .items_center()
                .overflow_hidden()
                .child(pane_icon)
                .child(
                    div()
                        .max_w(px(210.0))
                        .truncate()
                        .mr_0p5()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(text_primary())
                        .child(pane_title),
                )
                .child(
                    Button::new((side_prefix, 1usize))
                        .xsmall()
                        .ghost()
                        .compact()
                        .icon(IconName::ChevronUp)
                        .tooltip(t.nav_up_tooltip())
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.navigate_up(tab_idx, is_local, window, cx);
                        })),
                )
                .child(
                    Button::new((side_prefix, 2usize))
                        .xsmall()
                        .ghost()
                        .compact()
                        .icon(IconName::RefreshCw)
                        .loading(is_listing)
                        .tooltip(t.refresh_dir_tooltip())
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            if is_local {
                                this.refresh_local_pane(tab_idx, window, cx);
                            } else {
                                this.refresh_remote_pane(tab_idx, window, cx);
                            }
                        })),
                )
                .child(
                    Button::new((side_prefix, 7usize))
                        .xsmall()
                        .compact()
                        .icon(if show_hidden {
                            IconName::Eye
                        } else {
                            IconName::EyeOff
                        })
                        .with_variant(if show_hidden {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Ghost
                        })
                        .tooltip(t.toggle_hidden_btn(show_hidden))
                        .on_click(cx.listener(move |this, _ev, _win, cx| {
                            this.toggle_show_hidden(tab_idx, cx);
                        })),
                ),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .when(can_transfer, |bar| {
                    bar.child(
                        Button::new((side_prefix, 3usize))
                            .xsmall()
                            .primary()
                            .icon(if is_local {
                                IconName::Upload
                            } else {
                                IconName::Download
                            })
                            .label(if is_local {
                                t.upload_btn()
                            } else {
                                t.download_btn()
                            })
                            .tooltip(if is_local {
                                t.upload_selected_tooltip()
                            } else {
                                t.download_selected_tooltip()
                            })
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                this.enqueue_selected_transfers(tab_idx, is_local, cx);
                            })),
                    )
                })
                .child(
                    Button::new((side_prefix, 4usize))
                        .xsmall()
                        .secondary()
                        .compact()
                        .icon(IconName::FolderPlus)
                        .tooltip(t.new_folder_tooltip())
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.open_new_folder_prompt(tab_idx, is_local, window, cx);
                        })),
                )
                .when_some(single_for_rename, |bar, sel_entry| {
                    bar.child(
                        Button::new((side_prefix, 5usize))
                            .xsmall()
                            .secondary()
                            .compact()
                            .icon(IconName::Pencil)
                            .tooltip(t.rename_selected_tooltip())
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.open_rename_prompt(tab_idx, is_local, &sel_entry, window, cx);
                            })),
                    )
                })
                .when(can_delete || is_delete_active, |bar| {
                    bar.child(
                        Button::new((side_prefix, 6usize))
                            .xsmall()
                            .danger()
                            .compact()
                            .icon(IconName::Trash)
                            .loading(is_delete_revealed)
                            .disabled(is_delete_active)
                            .tooltip(if is_delete_active {
                                t.deleting_in_progress_tooltip()
                            } else {
                                t.delete_selected_tooltip()
                            })
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                this.open_delete_selected_confirm(tab_idx, is_local, cx);
                            })),
                    )
                })
                .child(
                    div().w(px(140.0)).child(
                        Input::new(filter_input)
                            .xsmall()
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(text_muted()))
                            .cleanable(true),
                    ),
                )
                .when(!is_local, |bar| {
                    bar.child(div().w(px(1.0)).h(px(16.0)).mx_0p5().bg(border_subtle()))
                        .child(
                            Button::new(("disconnect-remote-session", tab_idx))
                                .xsmall()
                                .danger()
                                .compact()
                                .icon(IconName::Unplug)
                                .tooltip(t.disconnect_btn())
                                .on_click(cx.listener(move |this, _ev, _win, cx| {
                                    this.disconnect_tab(tab_idx, cx);
                                })),
                        )
                }),
        )
        .into_any_element()
}

fn render_pane_breadcrumb_bar(
    tab_idx: usize,
    is_local: bool,
    is_editing_path: bool,
    path_input: &Entity<InputState>,
    breadcrumbs: Vec<(String, String)>,
    activity: Option<PaneActivityView>,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let t = i18n();
    let side_prefix = if is_local { "local" } else { "remote" };

    let content = if is_editing_path {
        h_flex()
            .flex_1()
            .gap_1p5()
            .items_center()
            .child(div().flex_1().child(Input::new(path_input).xsmall()))
            .child(
                Button::new((side_prefix, 10usize))
                    .xsmall()
                    .primary()
                    .label(t.go_path_btn())
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        let target = if is_local {
                            this.tabs[tab_idx]
                                .local_path_input
                                .read(cx)
                                .value()
                                .to_string()
                        } else {
                            this.tabs[tab_idx]
                                .remote_path_input
                                .read(cx)
                                .value()
                                .to_string()
                        };
                        this.jump_to_path(tab_idx, is_local, target, window, cx);
                    })),
            )
            .child(
                Button::new((side_prefix, 11usize))
                    .xsmall()
                    .ghost()
                    .icon(IconName::X)
                    .on_click(cx.listener(move |this, _ev, _win, cx| {
                        if is_local {
                            this.tabs[tab_idx].local_path_editing = false;
                        } else {
                            this.tabs[tab_idx].remote_path_editing = false;
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    } else {
        let items: Vec<AnyElement> = breadcrumbs
            .into_iter()
            .enumerate()
            .map(|(c_idx, (label, target_path))| {
                h_flex()
                    .gap_0p5()
                    .items_center()
                    .when(c_idx > 0, |el| {
                        el.child(
                            Icon::new(IconName::ChevronRight)
                                .xsmall()
                                .text_color(text_muted()),
                        )
                    })
                    .child(
                        Button::new((side_prefix, 100 + c_idx))
                            .xsmall()
                            .ghost()
                            .compact()
                            .label(label)
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.jump_to_path(
                                    tab_idx,
                                    is_local,
                                    target_path.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .into_any_element()
            })
            .collect();

        h_flex()
            .flex_1()
            .gap_0p5()
            .items_center()
            .overflow_hidden()
            .children(items)
            .into_any_element()
    };

    let activity_accent = activity.as_ref().map(|a| match a.kind {
        PaneActivityKind::Listing => accent_blue(),
        PaneActivityKind::Deleting => accent_red(),
    });
    let activity_status = activity.map(|act| {
        let kind = act.kind;
        let accent = match kind {
            PaneActivityKind::Listing => accent_blue(),
            PaneActivityKind::Deleting => accent_red(),
        };
        let label_color = match kind {
            PaneActivityKind::Listing => text_muted(),
            PaneActivityKind::Deleting => accent_red(),
        };
        h_flex()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .child(Spinner::new().xsmall().color(accent))
            .child(
                div()
                    .text_xs()
                    .text_color(label_color)
                    .whitespace_nowrap()
                    .child(act.label),
            )
            .child(
                Button::new((side_prefix, 13usize))
                    .xsmall()
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .label(t.cancel_btn())
                    .tooltip(act.cancel_tooltip)
                    .on_click(cx.listener(move |this, _ev, window, cx| match kind {
                        PaneActivityKind::Deleting => {
                            this.cancel_pane_delete(tab_idx, is_local, cx);
                        }
                        PaneActivityKind::Listing => {
                            this.cancel_pane_listing(tab_idx, is_local, window, cx);
                        }
                    })),
            )
    });
    let is_busy = activity_status.is_some();

    h_flex()
        .relative()
        .w_full()
        .h(px(32.0))
        .px_3()
        .gap_1()
        .bg(bg_elevated())
        .border_b_1()
        .border_color(border_subtle())
        .justify_between()
        .items_center()
        .child(content)
        .when_some(activity_status, |bar, status| bar.child(status))
        // Indeterminate sweep riding on the bar's bottom edge.
        .when_some(activity_accent, |bar, accent| {
            bar.child(
                div().absolute().left_0().right_0().bottom_0().child(
                    Progress::new((
                        if is_local {
                            "pane-activity-local"
                        } else {
                            "pane-activity-remote"
                        },
                        tab_idx,
                    ))
                    .loading(true)
                    .with_size(px(2.0))
                    .color(accent),
                ),
            )
        })
        .when(!is_editing_path && !is_busy, |bar| {
            bar.child(
                Button::new((side_prefix, 12usize))
                    .xsmall()
                    .ghost()
                    .compact()
                    .icon(IconName::Pencil)
                    .tooltip(t.edit_path_tooltip())
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        let tab = &mut this.tabs[tab_idx];
                        if is_local {
                            tab.local_path_editing = true;
                            let path_val = tab.local_path.clone();
                            tab.local_path_input.update(cx, |s, cx| {
                                s.set_value(path_val, window, cx);
                                s.focus(window, cx);
                            });
                        } else {
                            tab.remote_path_editing = true;
                            let path_val = tab.remote_path.clone();
                            tab.remote_path_input.update(cx, |s, cx| {
                                s.set_value(path_val, window, cx);
                                s.focus(window, cx);
                            });
                        }
                        cx.notify();
                    })),
            )
        })
        .into_any_element()
}

pub struct NativeFileListElement {
    host: Arc<NativeFileListHost>,
    ws_entity: Entity<RustduckWorkspace>,
    tab_idx: usize,
    is_local: bool,
    remote_protocol: Option<crate::models::ProtocolKind>,
    remote_drag_ctx: Option<RemoteDragContext>,
    is_connected: bool,
    settings_open: bool,
    current_path: String,
    is_dark: bool,
    sort_col: SortColumn,
    sort_ascending: bool,
    has_parent: bool,
    entries_revision: u64,
    rows: Arc<Vec<NativeRowViewModel>>,
    entries: Arc<Vec<FileEntry>>,
    selected_paths: Vec<String>,
}

impl Element for NativeFileListElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::from((
            if self.is_local {
                "native-file-list-local"
            } else {
                "native-file-list-remote"
            },
            self.tab_idx,
        )))
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let scale = window.scale_factor().clamp(0.5, 8.0);
        let viewport = window.viewport_size();
        let sanitized = sanitize_pane_bounds_px(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            f32::from(viewport.width),
            f32::from(viewport.height),
            scale,
        );
        let (x, y, w, h) = sanitized.unwrap_or((0, 0, 0, 0));
        let visible = sanitized.is_some()
            && compute_pane_visibility(self.is_connected, self.settings_open, w, h);

        let snapshot = NativePaneSnapshot {
            tab_idx: self.tab_idx,
            is_local: self.is_local,
            remote_protocol: self.remote_protocol,
            remote_drag_ctx: self.remote_drag_ctx.clone(),
            current_path: self.current_path.clone(),
            bounds_px: (x, y, w, h),
            scale_factor: scale,
            visible,
            is_dark: self.is_dark,
            sort_col: self.sort_col,
            sort_ascending: self.sort_ascending,
            has_parent: self.has_parent,
            entries_revision: self.entries_revision,
            rows: Arc::clone(&self.rows),
            entries: Arc::clone(&self.entries),
            selected_paths: self.selected_paths.clone(),
        };
        self.host.sync_pane(window, &snapshot);

        let events = self.host.drain_events();
        if !events.is_empty() {
            let ws_entity = self.ws_entity.clone();
            let tab_idx = self.tab_idx;
            window.defer(cx, move |window, cx| {
                ws_entity.update(cx, |ws, cx| {
                    ws.handle_native_pane_events(tab_idx, events, window, cx);
                });
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_pane_file_table(
    tab_idx: usize,
    is_local: bool,
    ws: &RustduckWorkspace,
    current_path: String,
    has_parent: bool,
    entries_revision: u64,
    rows: Arc<Vec<NativeRowViewModel>>,
    entries: Arc<Vec<FileEntry>>,
    selected_paths: Vec<String>,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let tab = &ws.tabs[tab_idx];
    let element = NativeFileListElement {
        host: Arc::clone(&ws.native_file_list_host),
        ws_entity: cx.entity(),
        tab_idx,
        is_local,
        remote_protocol: if is_local {
            None
        } else {
            tab.connected_protocol.or(Some(tab.form.protocol))
        },
        remote_drag_ctx: if is_local {
            None
        } else {
            tab.remote_backend.as_ref().map(|b| RemoteDragContext {
                backend: Arc::clone(b),
                transfer_manager: ws.transfer_manager.clone(),
            })
        },
        is_connected: tab.is_connected,
        settings_open: should_hide_native_file_lists(
            tab.is_connected,
            ws.settings_open,
            tab.has_action_modal(),
            ws.update_modal_open,
        ),
        current_path,
        is_dark: is_dark_theme(),
        sort_col: tab.sort_column,
        sort_ascending: tab.sort_ascending,
        has_parent,
        entries_revision,
        rows,
        entries,
        selected_paths,
    };

    div()
        .flex_1()
        .w_full()
        .min_h_0()
        .overflow_hidden()
        .child(element)
        .into_any_element()
}

fn render_pane_footer(
    dir_count: usize,
    file_count: usize,
    total_bytes: u64,
    selected_count: usize,
    primary_selected_name: Option<&str>,
) -> AnyElement {
    let t = i18n();
    h_flex()
        .w_full()
        .h(px(26.0))
        .px_3()
        .bg(bg_panel())
        .border_t_1()
        .border_color(border_subtle())
        .justify_between()
        .items_center()
        .child(
            div()
                .text_xs()
                .text_color(text_muted())
                .child(t.pane_footer_summary(dir_count, file_count, &format_bytes(total_bytes))),
        )
        .child(
            div()
                .text_xs()
                .text_color(if selected_count > 0 {
                    accent_blue()
                } else {
                    text_muted()
                })
                .child(t.pane_footer_multi_selection(selected_count, primary_selected_name)),
        )
        .into_any_element()
}
