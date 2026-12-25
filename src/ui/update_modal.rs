use crate::i18n::i18n;
use crate::models::format_bytes;
use crate::services::update_checker::{
    GITHUB_RELEASES_PAGE_URL, UpdateCheckState, UpdateFailureKind, UpdateInstallState,
    progress_percent,
};
use crate::ui::settings_modal::APP_VERSION;
use crate::ui::workspace::RustduckWorkspace;
use crate::ui::{
    accent_amber, accent_blue, accent_green, accent_red, bg_canvas, bg_elevated, bg_panel,
    border_strong, border_subtle, text_muted, text_primary, text_secondary,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, FontWeight, IntoElement, MouseButton, div, img, prelude::*, px,
};
use std::time::Instant;

pub const UPDATE_MODAL_WIDTH_PX: f32 = 560.0;
pub const UPDATE_MODAL_MAX_HEIGHT_PX: f32 = 540.0;
pub const UPDATE_NOTES_MAX_HEIGHT_PX: f32 = 240.0;

/// Policy describing what clicking backdrop, close button, or pressing Esc does for the update modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalCloseAction {
    Ignore,
    HideOnly,
    CloseAndClearFailure,
    Close,
}

/// Resolves modal dismiss semantics for the current [`UpdateInstallState`].
pub fn resolve_modal_close_action(state: &UpdateInstallState) -> ModalCloseAction {
    match state {
        UpdateInstallState::Installing { .. } => ModalCloseAction::Ignore,
        UpdateInstallState::Downloading { .. } => ModalCloseAction::HideOnly,
        UpdateInstallState::Failed { .. } => ModalCloseAction::CloseAndClearFailure,
        UpdateInstallState::Idle | UpdateInstallState::ReadyToInstall { .. } => {
            ModalCloseAction::Close
        }
    }
}

/// Renders the standalone Sparkle-style software update modal across all 7 lifecycle states.
pub fn render_update_modal(
    ws: &RustduckWorkspace,
    active_transfer_count: usize,
    cx: &mut Context<RustduckWorkspace>,
) -> AnyElement {
    let t = i18n();
    let is_installing = matches!(ws.update_install, UpdateInstallState::Installing { .. });

    let header = h_flex()
        .w_full()
        .h(px(46.0))
        .px_4()
        .bg(bg_panel())
        .border_b_1()
        .border_color(border_subtle())
        .justify_between()
        .items_center()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(img("icons/brand_logo.png").size(px(20.0)))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary())
                        .child(t.update_modal_title()),
                ),
        )
        .when(!is_installing, |hdr| {
            hdr.child(
                Button::new("close-update-modal")
                    .xsmall()
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .tooltip(t.update_modal_close_btn())
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.close_update_modal(cx);
                    })),
            )
        });

    let (body_el, footer_el): (AnyElement, Option<AnyElement>) = match &ws.update_install {
        // Status 6: Installing (closing disabled)
        UpdateInstallState::Installing { version } => {
            let body = v_flex()
                .w_full()
                .py_8()
                .gap_3()
                .items_center()
                .justify_center()
                .child(Spinner::new().large().color(accent_blue()))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_primary())
                        .child(t.about_update_installing(version)),
                )
                .into_any_element();
            (body, None)
        }
        // Status 5: ReadyToInstall (reacting live to active_transfer_count)
        UpdateInstallState::ReadyToInstall { version, .. } => {
            let has_active_transfers = active_transfer_count > 0;
            let card_border = if has_active_transfers {
                accent_amber()
            } else {
                accent_green()
            };
            let card_icon = if has_active_transfers {
                IconName::Info
            } else {
                IconName::CircleCheck
            };
            let desc = if has_active_transfers {
                t.update_modal_ready_active_transfers_desc(version, active_transfer_count)
            } else {
                t.update_modal_ready_no_transfers_desc(version)
            };

            let body = v_flex()
                .w_full()
                .gap_3()
                .child(
                    h_flex()
                        .w_full()
                        .p_3p5()
                        .gap_3()
                        .rounded(px(10.0))
                        .bg(bg_panel())
                        .border_1()
                        .border_color(card_border)
                        .items_start()
                        .child(
                            div()
                                .pt_0p5()
                                .flex_shrink_0()
                                .child(Icon::new(card_icon).small().text_color(card_border)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(text_primary())
                                        .child(t.update_modal_ready_title(version)),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .text_xs()
                                        .text_color(text_secondary())
                                        .child(desc),
                                ),
                        ),
                )
                .into_any_element();

            let restart_btn = if has_active_transfers {
                Button::new("update-modal-confirm-restart")
                    .small()
                    .danger()
                    .icon(IconName::RefreshCw)
                    .label(t.update_modal_abort_transfers_and_restart_btn())
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.confirm_restart_to_apply_update(cx);
                    }))
            } else {
                Button::new("update-modal-confirm-restart")
                    .small()
                    .primary()
                    .icon(IconName::RefreshCw)
                    .label(t.update_modal_restart_now_btn())
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.confirm_restart_to_apply_update(cx);
                    }))
            };

            let footer = h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    Button::new("update-modal-cancel-staged")
                        .small()
                        .ghost()
                        .label(t.update_modal_cancel_install_btn())
                        .on_click(cx.listener(|this, _ev, _win, cx| {
                            this.cancel_staged_update_install(cx);
                        })),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Button::new("update-modal-restart-later")
                                .small()
                                .secondary()
                                .label(t.update_modal_restart_later_btn())
                                .on_click(cx.listener(|this, _ev, _win, cx| {
                                    this.close_update_modal(cx);
                                })),
                        )
                        .child(restart_btn),
                )
                .into_any_element();

            (body, Some(footer))
        }
        // Status 4: Downloading
        UpdateInstallState::Downloading {
            version,
            downloaded,
            total,
            bytes_per_sec,
        } => {
            let pct = progress_percent(*downloaded, *total);
            let bytes_label = if *total > 0 {
                format!("{} / {}", format_bytes(*downloaded), format_bytes(*total))
            } else {
                format_bytes(*downloaded)
            };
            let speed_str = format_transfer_speed(*bytes_per_sec);
            let right_meta = if speed_str.is_empty() {
                format!("{pct}%")
            } else {
                format!("{pct}% · {speed_str}")
            };

            let progress_bar = if *total == 0 {
                Progress::new("update-modal-download-progress")
                    .loading(true)
                    .color(accent_blue())
                    .w_full()
            } else {
                Progress::new("update-modal-download-progress")
                    .value(pct as f32)
                    .color(accent_blue())
                    .w_full()
            };

            let body = v_flex()
                .w_full()
                .gap_3p5()
                .child(
                    h_flex()
                        .w_full()
                        .gap_3()
                        .items_center()
                        .child(img("icons/brand_logo.png").size(px(36.0)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(text_primary())
                                        .child(t.about_update_downloading(version, pct)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(text_muted())
                                        .child(format!("v{APP_VERSION} → v{version}")),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .child(progress_bar)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(text_secondary())
                                        .child(bytes_label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(accent_blue())
                                        .child(right_meta),
                                ),
                        ),
                )
                .when(active_transfer_count > 0, |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .p_2p5()
                            .gap_2()
                            .rounded(px(8.0))
                            .bg(bg_panel())
                            .border_1()
                            .border_color(border_subtle())
                            .items_start()
                            .child(
                                div()
                                    .pt_0p5()
                                    .flex_shrink_0()
                                    .child(Icon::new(IconName::Info).xsmall().text_color(accent_blue())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(text_secondary())
                                    .child(t.update_modal_downloading_active_transfers_hint(
                                        active_transfer_count,
                                    )),
                            ),
                    )
                })
                .into_any_element();

            let footer = h_flex()
                .w_full()
                .justify_end()
                .items_center()
                .gap_2()
                .child(
                    Button::new("update-modal-hide-download")
                        .small()
                        .secondary()
                        .label(t.update_modal_hide_download_btn())
                        .on_click(cx.listener(|this, _ev, _win, cx| {
                            this.close_update_modal(cx);
                        })),
                )
                .child(
                    Button::new("update-modal-cancel-download")
                        .small()
                        .danger()
                        .icon(IconName::X)
                        .label(t.update_modal_cancel_download_btn())
                        .on_click(cx.listener(|this, _ev, _win, cx| {
                            this.cancel_update_download(cx);
                        })),
                )
                .into_any_element();

            (body, Some(footer))
        }
        // Status 7a: Install or PreviousRollback Failed
        UpdateInstallState::Failed {
            message,
            release_url,
            kind,
        } => {
            let has_available_details = matches!(
                ws.update_state,
                UpdateCheckState::UpdateAvailable { .. }
            );
            let show_back_to_details =
                has_available_details && *kind == UpdateFailureKind::DownloadOrApply;
            let can_retry_download = *kind == UpdateFailureKind::DownloadOrApply
                && matches!(
                    &ws.update_state,
                    UpdateCheckState::UpdateAvailable { update, .. }
                        if update.can_self_apply && update.artifact.is_some()
                );
            let manual_url = release_url.clone().or_else(|| match &ws.update_state {
                UpdateCheckState::UpdateAvailable { update, .. } => {
                    Some(update.release_url.clone())
                }
                _ => None,
            });

            let body = render_error_card(message.clone());

            let primary_action = if can_retry_download {
                Button::new("update-modal-retry-download")
                    .small()
                    .primary()
                    .icon(IconName::RefreshCw)
                    .label(t.update_modal_retry_download_btn())
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.start_update_install(cx);
                    }))
            } else {
                Button::new("update-modal-recheck-after-fail")
                    .small()
                    .primary()
                    .icon(IconName::RefreshCw)
                    .label(t.update_modal_recheck_btn())
                    .on_click(cx.listener(|this, _ev, _win, cx| {
                        this.trigger_update_check(true, true, cx);
                    }))
            };

            let footer = h_flex()
                .w_full()
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap_2()
                .child(div().when(show_back_to_details, |slot| {
                    slot.child(
                        Button::new("update-modal-back-to-details")
                            .small()
                            .ghost()
                            .label(t.update_modal_back_to_details_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.return_from_update_failure_to_details(cx);
                            })),
                    )
                }))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .when_some(manual_url, |row, url| {
                            row.child(
                                Button::new("update-modal-manual-download")
                                    .small()
                                    .secondary()
                                    .icon(IconName::ExternalLink)
                                    .label(t.update_modal_manual_download_btn())
                                    .on_click(move |_ev, _win, _cx| {
                                        RustduckWorkspace::open_url_in_browser(&url);
                                    }),
                            )
                        })
                        .child(primary_action)
                        .child(
                            Button::new("update-modal-close-after-fail")
                                .small()
                                .ghost()
                                .label(t.update_modal_close_btn())
                                .on_click(cx.listener(|this, _ev, _win, cx| {
                                    this.close_update_modal(cx);
                                })),
                        ),
                )
                .into_any_element();

            (body, Some(footer))
        }
        // Install is Idle: dispatch on UpdateCheckState
        UpdateInstallState::Idle => match &ws.update_state {
            // Status 1: Checking
            UpdateCheckState::Checking => {
                let body = v_flex()
                    .w_full()
                    .py_8()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().large().color(accent_blue()))
                    .child(
                        div()
                            .text_sm()
                            .text_color(text_secondary())
                            .child(t.about_update_checking()),
                    )
                    .into_any_element();
                let footer = h_flex()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .child(
                        Button::new("update-modal-close-checking")
                            .small()
                            .ghost()
                            .label(t.update_modal_close_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.close_update_modal(cx);
                            })),
                    )
                    .into_any_element();
                (body, Some(footer))
            }
            // Status 2: UpToDate
            UpdateCheckState::UpToDate { .. } => {
                let body = v_flex()
                    .w_full()
                    .py_7()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .size(px(28.0))
                            .text_color(accent_green()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(text_primary())
                            .child(t.about_update_up_to_date(APP_VERSION)),
                    )
                    .into_any_element();
                let footer = h_flex()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .child(
                        Button::new("update-modal-close-uptodate")
                            .small()
                            .primary()
                            .label(t.update_modal_close_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.close_update_modal(cx);
                            })),
                    )
                    .into_any_element();
                (body, Some(footer))
            }
            // Idle (fallback if opened before any check has completed)
            UpdateCheckState::Idle => {
                let body = v_flex()
                    .w_full()
                    .py_7()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Info)
                            .size(px(26.0))
                            .text_color(accent_blue()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(text_secondary())
                            .child(t.about_update_idle_desc()),
                    )
                    .into_any_element();
                let footer = h_flex()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-modal-check-from-idle")
                            .small()
                            .primary()
                            .icon(IconName::RefreshCw)
                            .label(t.update_modal_recheck_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.trigger_update_check(true, true, cx);
                            })),
                    )
                    .child(
                        Button::new("update-modal-close-idle")
                            .small()
                            .ghost()
                            .label(t.update_modal_close_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.close_update_modal(cx);
                            })),
                    )
                    .into_any_element();
                (body, Some(footer))
            }
            // Status 7b: Check Failed
            UpdateCheckState::Failed(err) => {
                let body = render_error_card(t.about_update_failed(err));
                let footer = h_flex()
                    .w_full()
                    .justify_end()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-modal-manual-download-check-fail")
                            .small()
                            .secondary()
                            .icon(IconName::ExternalLink)
                            .label(t.update_modal_manual_download_btn())
                            .on_click(|_ev, _win, _cx| {
                                RustduckWorkspace::open_url_in_browser(GITHUB_RELEASES_PAGE_URL);
                            }),
                    )
                    .child(
                        Button::new("update-modal-recheck-check-fail")
                            .small()
                            .primary()
                            .icon(IconName::RefreshCw)
                            .label(t.update_modal_recheck_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.trigger_update_check(true, true, cx);
                            })),
                    )
                    .child(
                        Button::new("update-modal-close-check-fail")
                            .small()
                            .ghost()
                            .label(t.update_modal_close_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.close_update_modal(cx);
                            })),
                    )
                    .into_any_element();
                (body, Some(footer))
            }
            // Status 3: UpdateAvailable + Idle
            UpdateCheckState::UpdateAvailable { update, .. } => {
                let release_url_header = update.release_url.clone();
                let release_url_btn = update.release_url.clone();
                let release_date = format_release_date(&update.pub_date)
                    .map(|date| t.update_modal_released_on(&date));
                let note_blocks = parse_release_notes(&update.notes);
                let can_self_apply = update.can_self_apply && update.artifact.is_some();

                let summary_card = h_flex()
                    .w_full()
                    .p_3()
                    .gap_3()
                    .rounded(px(10.0))
                    .bg(bg_panel())
                    .border_1()
                    .border_color(border_subtle())
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_3()
                            .items_center()
                            .child(img("icons/brand_logo.png").size(px(38.0)).flex_none())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(text_primary())
                                            .child(t.update_modal_available_heading()),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(px(99.0))
                                                    .bg(bg_elevated())
                                                    .border_1()
                                                    .border_color(border_subtle())
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(accent_blue())
                                                    .child(format!(
                                                        "v{APP_VERSION} → v{}",
                                                        update.version
                                                    )),
                                            )
                                            .when_some(release_date, |row, date_label| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(text_muted())
                                                        .child(date_label),
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("update-modal-view-github")
                            .xsmall()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .label(t.update_modal_view_on_github())
                            .on_click(move |_ev, _win, _cx| {
                                RustduckWorkspace::open_url_in_browser(&release_url_header);
                            }),
                    );

                let notes_content: Vec<AnyElement> = if note_blocks.is_empty() {
                    vec![
                        div()
                            .w_full()
                            .text_xs()
                            .text_color(text_muted())
                            .child(t.update_modal_release_notes_empty())
                            .into_any_element(),
                    ]
                } else {
                    note_blocks
                        .into_iter()
                        .enumerate()
                        .map(|(idx, block)| render_release_note_block(idx, block))
                        .collect()
                };

                let notes_section = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(text_secondary())
                            .child(t.update_modal_release_notes_title()),
                    )
                    .child(
                        v_flex()
                            .id("update-modal-release-notes")
                            .w_full()
                            .min_w_0()
                            .min_h(px(80.0))
                            .max_h(px(UPDATE_NOTES_MAX_HEIGHT_PX))
                            .p_3()
                            .gap_1p5()
                            .rounded(px(8.0))
                            .bg(bg_canvas())
                            .border_1()
                            .border_color(border_subtle())
                            .overflow_y_scrollbar()
                            .children(notes_content),
                    );

                let body = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(summary_card)
                    .child(notes_section)
                    .into_any_element();

                let primary_btn = if can_self_apply {
                    Button::new("update-modal-download-install")
                        .small()
                        .primary()
                        .icon(IconName::Download)
                        .label(t.update_modal_download_install_btn())
                        .on_click(cx.listener(|this, _ev, _win, cx| {
                            this.start_update_install(cx);
                        }))
                } else {
                    Button::new("update-modal-open-release-page")
                        .small()
                        .primary()
                        .icon(IconName::ExternalLink)
                        .label(t.update_modal_open_release_page_btn())
                        .on_click(move |_ev, _win, _cx| {
                            RustduckWorkspace::open_url_in_browser(&release_url_btn);
                        })
                };

                let footer = h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("update-modal-skip-version")
                            .small()
                            .ghost()
                            .label(t.update_modal_skip_version_btn())
                            .on_click(cx.listener(|this, _ev, _win, cx| {
                                this.skip_current_available_update(cx);
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("update-modal-remind-later")
                                    .small()
                                    .secondary()
                                    .label(t.update_modal_remind_later_btn())
                                    .on_click(cx.listener(|this, _ev, _win, cx| {
                                        this.close_update_modal(cx);
                                    })),
                            )
                            .child(primary_btn),
                    )
                    .into_any_element();

                (body, Some(footer))
            }
        },
    };

    let modal_card = v_flex()
        .id("update-modal-card")
        .track_focus(&ws.update_modal_focus)
        .w(px(UPDATE_MODAL_WIDTH_PX))
        .max_h(px(UPDATE_MODAL_MAX_HEIGHT_PX))
        .rounded(px(12.0))
        .bg(bg_elevated())
        .border_1()
        .border_color(border_strong())
        .overflow_hidden()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_ev, _win, cx| cx.stop_propagation())
        .child(header)
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .px_5()
                .py_4()
                .bg(bg_elevated())
                .child(body_el),
        )
        .when_some(footer_el, |card, footer| {
            card.child(
                div()
                    .w_full()
                    .px_5()
                    .py_3()
                    .bg(bg_panel())
                    .border_t_1()
                    .border_color(border_subtle())
                    .child(footer),
            )
        });

    div()
        .id("update-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.52))
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _ev, _win, cx| {
            this.close_update_modal(cx);
        }))
        .child(modal_card)
        .into_any_element()
}

fn render_error_card(message: String) -> AnyElement {
    h_flex()
        .id("update-modal-error-card")
        .w_full()
        .max_h(px(260.0))
        .p_3p5()
        .gap_3()
        .rounded(px(10.0))
        .bg(bg_panel())
        .border_1()
        .border_color(accent_red())
        .items_start()
        .overflow_y_scrollbar()
        .child(
            div()
                .pt_0p5()
                .flex_shrink_0()
                .child(Icon::new(IconName::Info).small().text_color(accent_red())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(accent_red())
                .child(message),
        )
        .into_any_element()
}

fn render_release_note_block(idx: usize, block: ReleaseNoteBlock) -> AnyElement {
    match block {
        ReleaseNoteBlock::Heading { level, text } => {
            let el = div()
                .w_full()
                .min_w_0()
                .when(idx > 0, |d| d.pt_1p5())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_primary());
            if level <= 2 {
                el.text_sm().child(text).into_any_element()
            } else {
                el.text_xs().child(text).into_any_element()
            }
        }
        ReleaseNoteBlock::Bullet(text) => h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_start()
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(accent_blue())
                    .child("•"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(text_secondary())
                    .child(text),
            )
            .into_any_element(),
        ReleaseNoteBlock::Paragraph(text) => div()
            .w_full()
            .min_w_0()
            .text_xs()
            .text_color(text_secondary())
            .child(text)
            .into_any_element(),
    }
}

/// Structured block parsed from GitHub Release markdown notes for native rendering
/// inside the update dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseNoteBlock {
    Heading { level: u8, text: String },
    Bullet(String),
    Paragraph(String),
}

/// Parses GitHub Release notes markdown into structured blocks (`Heading`, `Bullet`, `Paragraph`),
/// safely handling empty inputs, CRLF line endings, bare `#` headings, multi-byte UTF-8, and
/// inline markdown (`**bold**`, `` `code` ``, `[label](url)`).
pub fn parse_release_notes(raw: &str) -> Vec<ReleaseNoteBlock> {
    let mut blocks = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Ignore markdown horizontal rules (`---`, `***`, `___`)
        if trimmed.len() >= 3
            && (trimmed.bytes().all(|b| b == b'-')
                || trimmed.bytes().all(|b| b == b'*')
                || trimmed.bytes().all(|b| b == b'_'))
        {
            continue;
        }

        // ATX headings (`#`, `##`, `###`, ..., `######`) and bare `#` lines
        let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
        if hash_count > 0 {
            let rest = &trimmed[hash_count..];
            if rest.is_empty() {
                continue;
            }
            if (1..=6).contains(&hash_count)
                && (rest.starts_with(' ') || rest.starts_with('\t'))
            {
                let text = strip_inline_markdown(rest.trim());
                if !text.is_empty() {
                    blocks.push(ReleaseNoteBlock::Heading {
                        level: hash_count as u8,
                        text,
                    });
                }
                continue;
            }
        }

        // Unordered list bullets (`- item`, `* item`, `+ item`)
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
            .or_else(|| trimmed.strip_prefix("-\t"))
            .or_else(|| trimmed.strip_prefix("*\t"))
            .or_else(|| trimmed.strip_prefix("+\t"))
        {
            let text = strip_inline_markdown(rest.trim());
            if !text.is_empty() {
                blocks.push(ReleaseNoteBlock::Bullet(text));
            }
            continue;
        }

        let text = strip_inline_markdown(trimmed);
        if !text.is_empty() {
            blocks.push(ReleaseNoteBlock::Paragraph(text));
        }
    }
    blocks
}

fn strip_inline_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(end) = after_tick.find('`')
            && end > 0
        {
            out.push_str(&after_tick[..end]);
            rest = &after_tick[end + 1..];
            continue;
        }
        if let Some(after_bold) = rest.strip_prefix("**")
            && let Some(end) = after_bold.find("**")
            && end > 0
        {
            out.push_str(&strip_inline_markdown(&after_bold[..end]));
            rest = &after_bold[end + 2..];
            continue;
        }
        if let Some(after_strike) = rest.strip_prefix("~~")
            && let Some(end) = after_strike.find("~~")
            && end > 0
        {
            out.push_str(&strip_inline_markdown(&after_strike[..end]));
            rest = &after_strike[end + 2..];
            continue;
        }
        if let Some(after_open) = rest.strip_prefix('[')
            && let Some(close_bracket) = after_open.find(']')
            && let Some(after_paren) = after_open[close_bracket + 1..].strip_prefix('(')
            && let Some(close_paren) = after_paren.find(')')
        {
            let label = &after_open[..close_bracket];
            out.push_str(&strip_inline_markdown(label));
            rest = &after_paren[close_paren + 1..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Extracts a `YYYY-MM-DD` release date from an RFC3339 timestamp or ISO date string.
/// Returns `None` for empty, malformed, or short strings without panicking on multi-byte UTF-8.
pub fn format_release_date(pub_date: &str) -> Option<String> {
    let trimmed = pub_date.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let date_bytes = &bytes[..10];
    let valid_shape = date_bytes[0..4].iter().all(u8::is_ascii_digit)
        && date_bytes[4] == b'-'
        && date_bytes[5..7].iter().all(u8::is_ascii_digit)
        && date_bytes[7] == b'-'
        && date_bytes[8..10].iter().all(u8::is_ascii_digit);
    if !valid_shape {
        return None;
    }
    if bytes.len() > 10 && !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }

    // All 10 leading bytes are verified ASCII digits and '-', so slicing `&trimmed[..10]` is UTF-8 safe.
    let date_str = &trimmed[..10];
    let month: u32 = date_str[5..7].parse().ok()?;
    let day: u32 = date_str[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(date_str.to_string())
}

/// Formats a transfer rate in bytes/sec (e.g. `"1.5 MB/s"`), returning an empty string for `0`.
pub fn format_transfer_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        String::new()
    } else {
        format!("{}/s", crate::models::format_bytes(bytes_per_sec))
    }
}

const MIN_SPEED_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Tracks smoothed download throughput across progress samples for the update modal.
#[derive(Debug, Clone, Default)]
pub struct UpdateDownloadSpeedTracker {
    last_sample: Option<(u64, Instant)>,
    last_speed_bps: u64,
}

impl UpdateDownloadSpeedTracker {
    pub fn new() -> Self {
        Self {
            last_sample: None,
            last_speed_bps: 0,
        }
    }

    /// Records cumulative `downloaded` bytes at `now` and returns a smoothed transfer speed in
    /// bytes/sec. Returns `0` on the initial sample or after a byte regression, and preserves
    /// the last computed speed on zero or sub-threshold intervals so rapid or final chunks do not
    /// flash the readout back to `0`.
    pub fn record(&mut self, downloaded: u64, now: Instant) -> u64 {
        let Some((prev_bytes, prev_time)) = self.last_sample else {
            self.last_sample = Some((downloaded, now));
            self.last_speed_bps = 0;
            return 0;
        };

        if downloaded < prev_bytes {
            self.last_sample = Some((downloaded, now));
            self.last_speed_bps = 0;
            return 0;
        }

        let elapsed = now.saturating_duration_since(prev_time);
        if elapsed < MIN_SPEED_SAMPLE_INTERVAL {
            return self.last_speed_bps;
        }

        let delta_bytes = downloaded - prev_bytes;
        let instant = (delta_bytes as f64 / elapsed.as_secs_f64()).round() as u64;
        let smoothed = if self.last_speed_bps == 0 {
            instant
        } else {
            ((u128::from(self.last_speed_bps) * 3 + u128::from(instant)) / 4) as u64
        };
        self.last_sample = Some((downloaded, now));
        self.last_speed_bps = smoothed;
        smoothed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_parse_release_notes_handles_headings_bullets_inline_markdown_crlf_and_empty() {
        assert!(parse_release_notes("").is_empty());
        assert!(parse_release_notes("   \r\n\t\n  ").is_empty());

        let raw = concat!(
            "# H1 标题\r\n",
            "\r\n",
            "## What's Changed\r\n",
            "### Fixes\r\n",
            "#\r\n",
            "##   \r\n",
            "---\r\n",
            "- item with **bold** and `code`\r\n",
            "* [PR #12](https://example.com) by @dev\r\n",
            "- 修复了 **中文路径** 与 `SFTP` 的 [同步问题](https://example.com/issue/42)\r\n",
            "- [WIP] keep bracketed prefix and [**bold link**](https://example.com)\r\n",
            "普通段落说明 with **emphasis** and `inline_fn()`.\r\n",
        );

        let blocks = parse_release_notes(raw);
        assert_eq!(
            blocks,
            vec![
                ReleaseNoteBlock::Heading {
                    level: 1,
                    text: "H1 标题".to_string(),
                },
                ReleaseNoteBlock::Heading {
                    level: 2,
                    text: "What's Changed".to_string(),
                },
                ReleaseNoteBlock::Heading {
                    level: 3,
                    text: "Fixes".to_string(),
                },
                ReleaseNoteBlock::Bullet("item with bold and code".to_string()),
                ReleaseNoteBlock::Bullet("PR #12 by @dev".to_string()),
                ReleaseNoteBlock::Bullet(
                    "修复了 中文路径 与 SFTP 的 同步问题".to_string()
                ),
                ReleaseNoteBlock::Bullet(
                    "[WIP] keep bracketed prefix and bold link".to_string()
                ),
                ReleaseNoteBlock::Paragraph(
                    "普通段落说明 with emphasis and inline_fn().".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_format_release_date_and_speed_tracker() {
        assert_eq!(
            format_release_date("2026-12-23T08:47:03Z"),
            Some("2026-12-23".to_string())
        );
        assert_eq!(
            format_release_date("2026-12-23"),
            Some("2026-12-23".to_string())
        );
        assert_eq!(
            format_release_date(" 2026-12-23T08:47:03+08:00 "),
            Some("2026-12-23".to_string())
        );
        assert_eq!(format_release_date(""), None);
        assert_eq!(format_release_date("invalid"), None);
        assert_eq!(format_release_date("2026-9"), None);
        assert_eq!(format_release_date("2026年12月23日"), None);
        assert_eq!(format_release_date("2026-13-01"), None);
        assert_eq!(format_release_date("2026-12-23abc"), None);

        assert_eq!(format_transfer_speed(0), "");
        assert_eq!(format_transfer_speed(1_572_864), "1.5 MB/s");

        let mut tracker = UpdateDownloadSpeedTracker::new();
        let t0 = Instant::now();
        // First sample establishes baseline and returns 0
        assert_eq!(tracker.record(0, t0), 0);
        // Zero or sub-threshold elapsed before any established speed stays 0 without dividing by zero
        assert_eq!(tracker.record(1024, t0), 0);
        assert_eq!(tracker.record(2048, t0 + Duration::from_millis(20)), 0);
        // First valid interval (1 MiB in 1 second) adopts instant speed directly
        assert_eq!(
            tracker.record(1_048_576, t0 + Duration::from_secs(1)),
            1_048_576
        );
        // Zero-elapsed and sub-threshold ticks (e.g. final is_done chunk) preserve previous non-zero speed
        assert_eq!(
            tracker.record(1_048_576, t0 + Duration::from_secs(1)),
            1_048_576
        );
        assert_eq!(
            tracker.record(1_100_000, t0 + Duration::from_millis(1_020)),
            1_048_576
        );
        // Another 2 MiB in 1 second -> smoothed: (1_048_576 * 3 + 2_097_152) / 4 = 1_310_720
        assert_eq!(
            tracker.record(3_145_728, t0 + Duration::from_secs(2)),
            1_310_720
        );
        // Byte count regression (e.g. retry) resets speed cleanly to 0 even on a short interval
        assert_eq!(tracker.record(0, t0 + Duration::from_millis(2_010)), 0);
        // First interval after reset adopts instant speed cleanly without stale bias
        assert_eq!(
            tracker.record(524_288, t0 + Duration::from_millis(3_010)),
            524_288
        );
    }

    #[test]
    fn test_update_modal_close_policy() {
        use crate::services::update_checker::{UpdateFailureKind, UpdateInstallState};

        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::Installing {
                version: "0.5.0".into(),
            }),
            ModalCloseAction::Ignore
        );
        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::Downloading {
                version: "0.5.0".into(),
                downloaded: 50,
                total: 100,
                bytes_per_sec: 1024,
            }),
            ModalCloseAction::HideOnly
        );
        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::Failed {
                message: "disk full".into(),
                release_url: None,
                kind: UpdateFailureKind::DownloadOrApply,
            }),
            ModalCloseAction::CloseAndClearFailure
        );
        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::Failed {
                message: "rollback".into(),
                release_url: None,
                kind: UpdateFailureKind::PreviousRollback,
            }),
            ModalCloseAction::CloseAndClearFailure
        );
        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::Idle),
            ModalCloseAction::Close
        );
        assert_eq!(
            resolve_modal_close_action(&UpdateInstallState::ReadyToInstall {
                version: "0.5.0".into(),
                active_transfers: 1,
            }),
            ModalCloseAction::Close
        );
    }

    #[test]
    fn test_update_modal_layout_and_scroll_constraints() {
        let prod_src = include_str!("update_modal.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]");
        assert!(
            prod_src.contains("UPDATE_MODAL_WIDTH_PX: f32 = 560.0"),
            "Update modal width must be defined at 560px"
        );
        assert!(
            prod_src.contains("overflow_y_scrollbar()"),
            "Update modal release notes must use overflow_y_scrollbar()"
        );
    }
}
