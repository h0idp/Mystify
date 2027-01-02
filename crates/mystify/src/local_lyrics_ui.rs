//! Built-in custom lyrics and tap-to-sync `.lrc` editor for local audio files.
use super::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalLyricsEditor {
    pub uri: String,
    pub title: String,
    pub artist: String,
    /// `0` = Edit lines, `1` = Tap to sync.
    pub tab: usize,
    pub lines: Vec<(Option<u64>, String)>,
    pub selected: usize,
    pub new_line: String,
    pub opened: f64,
}

fn format_stamp(ms: Option<u64>) -> String {
    let Some(ms) = ms else {
        return "--:--.--".to_owned();
    };
    let cs_total = ms / 10;
    let mins = cs_total / 6000;
    let secs = (cs_total / 100) % 60;
    let cs = cs_total % 100;
    format!("{mins:02}:{secs:02}.{cs:02}")
}

impl Desk {
    fn apply_saved_local_lyrics(&mut self, uri: &str, lrc: &str) {
        let route = Route::Lyrics(uri.to_owned());
        let timed = lrc.contains('[') && lrc.contains(':');
        if let Some(mut parsed) = lyrics::parse_lrc(timed, lrc.as_bytes()) {
            parsed.provider_display_name = Some("Local file".into());
            self.pages.insert(route.clone(), Arc::new(Page::Lyrics(parsed)));
            self.errors.remove(&route);
        }
        self.reload(route);
    }

    pub fn open_local_lyrics_editor(&mut self, song: &Track, existing: Option<&lyrics::Lyrics>) {
        let mut lines = local_files::load_local_lyrics_editor_lines(&song.uri).unwrap_or_default();
        if lines.is_empty() {
            if let Some(l) = existing {
                let synced = l.sync_type != "UNSYNCED";
                for line in &l.lines {
                    let words = line.words.trim();
                    if !words.is_empty() {
                        lines.push((synced.then_some(line.start_ms), words.to_owned()));
                    }
                }
            }
        }
        let tab = if lines.is_empty() { 0 } else { 1 };
        self.v.local_lyrics_editor = Some(LocalLyricsEditor {
            uri: song.uri.clone(),
            title: song.title.clone(),
            artist: song.artist_names.clone(),
            tab,
            lines,
            selected: 0,
            new_line: String::new(),
            opened: 0.,
        });
    }

    pub fn import_local_lyrics_file(&mut self, ctx: &mut Context, song: &Track) {
        let Some(path) = native::pick_lyrics_file() else {
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            ctx.toast(Some(Icon::Warning), tr("Couldn’t read lyrics file"));
            return;
        };
        if bytes.len() > 256 * 1024 {
            ctx.toast(Some(Icon::Warning), tr("Lyrics file is too large"));
            return;
        }
        let text = local_files::decode_lyrics_bytes(&bytes);
        let parsed = local_files::parse_lrc_editor_lines(&text);
        if parsed.is_empty() {
            ctx.toast(Some(Icon::Warning), tr("No lyrics found in file"));
            return;
        }
        let lrc = local_files::format_lrc(&parsed);
        match local_files::save_local_lyrics(&song.uri, &lrc) {
            Ok(_) => {
                self.apply_saved_local_lyrics(&song.uri, &lrc);
                ctx.toast(Some(Icon::Check), tr("Local lyrics saved"));
            }
            Err(_) => {
                ctx.toast(Some(Icon::Warning), tr("Couldn’t save local lyrics"));
            }
        }
    }

    pub fn local_lyrics_modal(&mut self, ctx: &mut Context) {
        let Some(mut ed) = self.v.local_lyrics_editor.take() else {
            return;
        };
        if ed.opened == 0. {
            ed.opened = ctx.time;
        }
        let screen = ctx.screen;
        let w = (screen.width() - 64.).clamp(520., 760.);
        let h = (screen.height() - 88.).clamp(440., 680.);
        let area = Rect::from_center_size(screen.center(), vec2(w, h));
        let block = ctx.layer(Id::new("local-lyrics-scrim"), Order::Modal);
        ctx.interact(Id::new("local-lyrics-block"), screen, screen, block, Sense::Click);
        {
            let mut p = ctx.painter(block, screen);
            if !self.extra.reduce {
                p.blur(screen, 0., 16.);
            }
            p.fill(screen, 0., Color::black(0.48));
        }

        let mut close = ctx.pressed_outside(area) || ctx.input.take_key(Key::Escape);
        let mut save_now = false;
        let mut editing_text = false;
        let pos_ms = self.audio.position_ms;
        let playing_this = self
            .audio
            .now_playing
            .as_ref()
            .is_some_and(|t| t.uri == ed.uri);

        // Keyboard controls in Tap-to-sync mode while not typing in a field.
        let mut stamp_key = false;
        let mut clear_stamp_key = false;
        if ed.tab == 1 && !self.v.editing {
            stamp_key = ctx.input.take_key(Key::Enter);
            clear_stamp_key = ctx.input.take_key(Key::Backspace);
        }

        ctx.clear_focus_list();
        Panel::new(("local-lyrics-modal", ed.opened.to_bits()), area)
            .order(Order::Popup)
            .padding(24.)
            .corner(26.)
            .show(ctx, |ui| {
                let head = row(ui, 36.);
                let title_w = (head.width() - 46.).max(80.);
                text(ui, sub(head, 0., 0., title_w, 36.), tr("Local lyrics & sync"), 21., Weight::Bold, WHITE);
                if icon(ui, "local-lyrics-close", sub(head, head.width() - 36., 0., 36., 36.), Icon::Close, tr("Close"), false) {
                    close = true;
                }
                let sub_line = row(ui, 20.);
                let song_desc = if ed.artist.is_empty() {
                    ed.title.clone()
                } else {
                    format!("{} — {}", ed.title, ed.artist)
                };
                text(ui, sub_line, &song_desc, 13., Weight::Medium, MUTED);
                ui.space(10.);

                // Tabs + Import/Paste toolbar
                let bar = row(ui, 34.);
                let tabs = [tr("Edit text"), tr("Tap to sync")];
                let seg_w = 240.0f32.min(bar.width() * 0.45);
                ui.in_rect("local-lyrics-tabs", sub(bar, 0., 0., seg_w, 34.), |ui| {
                    ui.add(Segmented::new(&mut ed.tab, &tabs).width(seg_w));
                });
                let paste_lbl = tr("Paste lyrics");
                let imp_lbl = tr("Import .lrc");
                let paste_w = button_width(ui, paste_lbl, 12.5, 28., 106.);
                let imp_w = button_width(ui, imp_lbl, 12.5, 28., 106.);
                if pill(ui, "local-lyrics-paste", sub(bar, bar.width() - paste_w - imp_w - 8., 0., paste_w, 32.), paste_lbl, Some(Icon::Copy), false) {
                    if let Some(raw) = ui.ctx.clipboard_text() {
                        let parsed = local_files::parse_lrc_editor_lines(&raw);
                        if !parsed.is_empty() {
                            ed.lines = parsed;
                            ed.selected = 0;
                            ui.ctx.toast(Some(Icon::Check), tr("Lyrics pasted"));
                        } else {
                            ui.ctx.toast(Some(Icon::Warning), tr("Clipboard has no lyric lines"));
                        }
                    }
                }
                if pill(ui, "local-lyrics-import", sub(bar, bar.width() - imp_w, 0., imp_w, 32.), imp_lbl, Some(Icon::Upload), false) {
                    if let Some(path) = native::pick_lyrics_file() {
                        if let Ok(bytes) = std::fs::read(&path) {
                            if bytes.len() <= 256 * 1024 {
                                let text = local_files::decode_lyrics_bytes(&bytes);
                                let parsed = local_files::parse_lrc_editor_lines(&text);
                                if !parsed.is_empty() {
                                    if parsed.iter().any(|(s, _)| s.is_some()) {
                                        ed.tab = 1;
                                    }
                                    ed.lines = parsed;
                                    ed.selected = 0;
                                    ui.ctx.toast(Some(Icon::Check), tr("Lyrics loaded from file"));
                                } else {
                                    ui.ctx.toast(Some(Icon::Warning), tr("No lyrics found in file"));
                                }
                            } else {
                                ui.ctx.toast(Some(Icon::Warning), tr("Lyrics file is too large"));
                            }
                        } else {
                            ui.ctx.toast(Some(Icon::Warning), tr("Couldn’t read lyrics file"));
                        }
                    }
                }
                ui.space(10.);

                let list_h = (area.height() - 252.).max(140.);
                if ed.tab == 0 {
                    // Add-line bar
                    let add_row = row(ui, 36.);
                    let add_btn_w = button_width(ui, tr("Add line"), 12.5, 24., 86.);
                    let edit_w = (add_row.width() - add_btn_w - 8.).max(120.);
                    let r = ui.in_rect("local-lyrics-new-line", sub(add_row, 0., 0., edit_w, 34.), |ui| {
                        ui.add(TextEdit::new(&mut ed.new_line).hint(tr("Type a lyric line and press Add…")).width(edit_w))
                    });
                    editing_text |= r.focused;
                    let clicked_add = pill(ui, "local-lyrics-add-btn", sub(add_row, edit_w + 8., 0., add_btn_w, 34.), tr("Add line"), Some(Icon::Plus), false);
                    let enter_add = r.focused && ui.ctx.input.take_key(Key::Enter);
                    if (clicked_add || enter_add) && !ed.new_line.trim().is_empty() {
                        ed.lines.push((None, ed.new_line.trim().to_owned()));
                        ed.new_line.clear();
                        ed.selected = ed.lines.len().saturating_sub(1);
                    }
                    ui.space(8.);

                    let mut remove_idx = None;
                    ScrollArea::new().id("local-lyrics-edit-list").height(list_h).show(ui, |ui| {
                        ui.spacing = 4.;
                        for (i, (stamp, line_text)) in ed.lines.iter_mut().enumerate() {
                            let r = row(ui, 34.);
                            let stamp_s = format_stamp(*stamp);
                            text(ui, sub(r, 4., 0., 76., 34.), &stamp_s, 12.5, Weight::Medium, MUTED);
                            let input_w = (r.width() - 122.).max(80.);
                            let edit_r = ui.in_rect(("local-line-edit", i), sub(r, 82., 0., input_w, 32.), |ui| {
                                ui.add(TextEdit::new(line_text).width(input_w))
                            });
                            editing_text |= edit_r.focused;
                            if icon(ui, ("local-line-del", i), sub(r, r.width() - 32., 0., 32., 32.), Icon::Trash, tr("Remove line"), false) {
                                remove_idx = Some(i);
                            }
                        }
                        if ed.lines.is_empty() {
                            let empty = row(ui, 64.);
                            center(ui, empty, tr("Paste lyrics or add lines above."), 13.5, Weight::Regular, MUTED);
                        }
                    });
                    if let Some(i) = remove_idx {
                        ed.lines.remove(i);
                        if ed.selected >= ed.lines.len() {
                            ed.selected = ed.lines.len().saturating_sub(1);
                        }
                    }
                } else {
                    // Tap-to-sync controls
                    let hint = if playing_this {
                        tf("Playback: {time} — press Enter or Stamp to time the highlighted line.", &[("time", &format_stamp(Some(pos_ms)))])
                    } else {
                        tr("Start playing this local track, then press Enter or Stamp on each line.").to_owned()
                    };
                    let info_r = row(ui, 22.);
                    text(ui, info_r, &hint, 12.5, Weight::Regular, MUTED);
                    ui.space(6.);

                    let ctrl = row(ui, 34.);
                    let stamp_w = button_width(ui, tr("Stamp time"), 12.5, 32., 116.);
                    let stamp_clicked = pill(ui, "local-sync-stamp", sub(ctrl, 0., 0., stamp_w, 32.), tr("Stamp time"), Some(Icon::Clock), true);
                    let earlier_clicked = pill(ui, "local-sync-earlier", sub(ctrl, stamp_w + 8., 0., 70., 32.), "-0.1s", None, false);
                    let later_clicked = pill(ui, "local-sync-later", sub(ctrl, stamp_w + 86., 0., 70., 32.), "+0.1s", None, false);
                    let clear_clicked = pill(ui, "local-sync-clear", sub(ctrl, stamp_w + 164., 0., 82., 32.), tr("Clear"), None, false);

                    if (stamp_clicked || stamp_key) && !ed.lines.is_empty() {
                        let idx = ed.selected.min(ed.lines.len() - 1);
                        ed.lines[idx].0 = Some(pos_ms);
                        if idx + 1 < ed.lines.len() {
                            ed.selected = idx + 1;
                        }
                    }
                    if earlier_clicked && !ed.lines.is_empty() {
                        let idx = ed.selected.min(ed.lines.len() - 1);
                        if let Some(ms) = ed.lines[idx].0.as_mut() {
                            *ms = ms.saturating_sub(100);
                        }
                    }
                    if later_clicked && !ed.lines.is_empty() {
                        let idx = ed.selected.min(ed.lines.len() - 1);
                        if let Some(ms) = ed.lines[idx].0.as_mut() {
                            *ms = ms.saturating_add(100);
                        }
                    }
                    if (clear_clicked || clear_stamp_key) && !ed.lines.is_empty() {
                        let idx = ed.selected.min(ed.lines.len() - 1);
                        ed.lines[idx].0 = None;
                    }
                    ui.space(8.);

                    let mut clicked_row = None;
                    ScrollArea::new().id("local-lyrics-sync-list").height(list_h).show(ui, |ui| {
                        ui.spacing = 4.;
                        for (i, (stamp, line_text)) in ed.lines.iter().enumerate() {
                            let r = row(ui, 34.);
                            let selected = i == ed.selected;
                            let (resp, h) = hit(ui, ("local-sync-row", i), r, line_text);
                            if selected {
                                ui.painter().fill(r, 8., accent_color().fade(0.24));
                            } else if h > 0.01 {
                                ui.painter().fill(r, 8., Color::white(0.06 * h));
                            }
                            let stamp_s = format_stamp(*stamp);
                            text(
                                ui,
                                sub(r, 8., 0., 80., 34.),
                                &stamp_s,
                                12.5,
                                Weight::Semibold,
                                if stamp.is_some() { accent_color().lerp(WHITE, 0.35) } else { MUTED },
                            );
                            text(
                                ui,
                                sub(r, 92., 0., (r.width() - 100.).max(60.), 34.),
                                line_text,
                                14.,
                                if selected { Weight::Bold } else { Weight::Regular },
                                if selected { WHITE } else { MUTED.lerp(WHITE, 0.4) },
                            );
                            if resp.clicked() {
                                clicked_row = Some(i);
                            }
                        }
                        if ed.lines.is_empty() {
                            let empty = row(ui, 64.);
                            center(ui, empty, tr("Switch to Edit text or Paste lyrics first."), 13.5, Weight::Regular, MUTED);
                        }
                    });
                    if let Some(i) = clicked_row {
                        ed.selected = i;
                    }
                }

                ui.space(12.);
                let foot = row(ui, 36.);
                let save_w = button_width(ui, tr("Save .lrc"), 13., 36., 116.);
                let cancel_w = button_width(ui, tr("Cancel"), 13., 36., 96.);
                if pill(ui, "local-lyrics-cancel", sub(foot, foot.width() - save_w - cancel_w - 8., 0., cancel_w, 36.), tr("Cancel"), None, false) {
                    close = true;
                }
                if pill(ui, "local-lyrics-save", sub(foot, foot.width() - save_w, 0., save_w, 36.), tr("Save .lrc"), Some(Icon::Check), true) {
                    save_now = true;
                }
            });

        self.v.editing |= editing_text;
        if save_now {
            let lrc = local_files::format_lrc(&ed.lines);
            if lrc.trim().is_empty() {
                ctx.toast(Some(Icon::Warning), tr("Add at least one lyric line before saving"));
            } else {
                match local_files::save_local_lyrics(&ed.uri, &lrc) {
                    Ok(_) => {
                        self.apply_saved_local_lyrics(&ed.uri, &lrc);
                        ctx.toast(Some(Icon::Check), tr("Local lyrics saved"));
                        return;
                    }
                    Err(_) => {
                        ctx.toast(Some(Icon::Warning), tr("Couldn’t save local lyrics"));
                    }
                }
            }
        }
        if !close {
            self.v.local_lyrics_editor = Some(ed);
        } else {
            ctx.set_focus(None);
        }
        ctx.request_repaint();
    }
}
