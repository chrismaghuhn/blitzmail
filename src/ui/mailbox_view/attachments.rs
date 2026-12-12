//! The mailbox window's attachments: loading the lists, the chips in the
//! reading pane, opening, saving, and previews of images.
//!
//! Opening downloads the attachment into the cache and hands it to the
//! system's default program; programs (`.exe` and the like) are never opened,
//! only saved on request. Images are downloaded as soon as their mail is
//! shown: they come from the mail itself, so this tells no tracker anything.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, ElementId, FontWeight, PathPromptOptions, SharedString, Window, div, img,
    prelude::*, px,
};

use super::MailboxView;
use crate::models::attachment::{Attachment, is_risky, is_web_page, safe_file_name};
use crate::ui::{format, theme};
use crate::web::image_size;

/// Images up to this size are previewed in the reading pane.
const PREVIEW_LIMIT: u64 = 15 * 1024 * 1024;

impl MailboxView {
    pub(super) fn fetch_attachments(&mut self, cx: &mut Context<Self>) {
        let ids = self.state.attachments_to_fetch();
        if ids.is_empty() {
            return;
        }
        let requested = ids.clone();
        self.run(
            cx,
            move |db| async move { db.attachments_of(&ids).await },
            move |view, result, cx| {
                match result {
                    Ok(found) => {
                        view.state.insert_attachments(&requested, found);
                        view.fetch_previews(cx);
                    }
                    Err(error) => {
                        view.state.forget_attachments(&requested);
                        view.show_error("Couldn't load the attachments", &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Downloads the selected mail's images for their previews.
    pub(super) fn fetch_previews(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<Attachment> = self
            .state
            .selected_attachments()
            .iter()
            .filter(|attachment| {
                attachment.is_image()
                    && attachment.file_size() <= PREVIEW_LIMIT
                    && !self.previews.contains_key(&attachment.id)
                    && !self.busy.contains(&attachment.id)
            })
            .cloned()
            .collect();
        for attachment in wanted {
            self.busy.insert(attachment.id);
            let download = self.session.downloads.file(attachment.id);
            cx.spawn(async move |this, cx| {
                let result = download.result().await;
                this.update(cx, |view, cx| {
                    view.busy.remove(&attachment.id);
                    // No preview is no loss: the chip is still there.
                    if let Ok(path) = result {
                        if let Some(size) = header_of(&path).as_deref().and_then(image_size) {
                            view.preview_sizes.insert(attachment.id, size);
                        }
                        view.previews.insert(attachment.id, path);
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    pub(super) fn open_attachment(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        if is_risky(&attachment.name) {
            self.status = Some(
                format!(
                    "BlitzMail doesn't open programs from mails: save “{}” (↓) if you trust it",
                    attachment.name
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let (id, name) = (attachment.id, attachment.name.clone());
        if is_web_page(&name) && self.confirm_open != Some(id) {
            self.confirm_open = Some(id);
            self.status = Some(
                format!(
                    "“{name}” opens in your browser. Pages from mails can pose as sign-in \
                     pages: never enter a password there. Click again to open it"
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.confirm_open = None;
        self.status = Some(format!("Opening “{name}”…").into());
        self.busy.insert(id);
        let download = self.session.downloads.file(id);
        cx.spawn(async move |this, cx| {
            let result = download.result().await;
            this.update(cx, |view, cx| {
                view.busy.remove(&id);
                match result {
                    Ok(path) => {
                        (view.open_file)(&path, cx);
                        view.status = Some(format!("Opened “{name}”").into());
                    }
                    Err(error) => view.show_error(&format!("Couldn't open “{name}”"), &error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn save_attachment(&mut self, attachment: &Attachment, cx: &mut Context<Self>) {
        let (id, name) = (attachment.id, attachment.name.clone());
        let folder = downloads_folder();
        let chosen = cx.prompt_for_new_path(&folder, Some(&safe_file_name(&name)));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(target))) = chosen.await else {
                return;
            };
            let Ok(download) = this.update(cx, |view, cx| {
                view.busy.insert(id);
                view.status = Some(format!("Saving “{name}”…").into());
                cx.notify();
                view.session.downloads.save(id, target)
            }) else {
                return;
            };
            let result = download.result().await;
            this.update(cx, |view, cx| {
                view.busy.remove(&id);
                match result {
                    Ok(path) => view.status = Some(format!("Saved {}", path.display()).into()),
                    Err(error) => view.show_error(&format!("Couldn't save “{name}”"), &error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Asks for a folder and saves every attachment of the selected mail
    /// there (embedded images aside), under names that don't overwrite.
    pub(super) fn save_all_attachments(&mut self, cx: &mut Context<Self>) {
        let attachments: Vec<Attachment> = self
            .state
            .selected_attachments()
            .iter()
            .filter(|attachment| !attachment.embedded)
            .cloned()
            .collect();
        if attachments.is_empty() {
            self.status = Some("No attachments here".into());
            cx.notify();
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Save attachments here".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(folders))) = chosen.await else {
                return;
            };
            let Some(folder) = folders.into_iter().next() else {
                return;
            };
            this.update(cx, |view, cx| view.save_all_to(attachments, &folder, cx))
                .ok();
        })
        .detach();
    }

    /// Saves `attachments` into `folder`, one after another.
    pub(super) fn save_all_to(
        &mut self,
        attachments: Vec<Attachment>,
        folder: &Path,
        cx: &mut Context<Self>,
    ) {
        let count = attachments.len();
        self.status = Some(format!("Saving {count} attachments…").into());
        let mut taken = Vec::new();
        let downloads: Vec<_> = attachments
            .iter()
            .map(|attachment| {
                let target = unused_path(folder, &attachment.name, &taken);
                taken.push(target.clone());
                self.session.downloads.save(attachment.id, target)
            })
            .collect();
        let folder = folder.to_path_buf();
        cx.spawn(async move |this, cx| {
            let mut failed = Vec::new();
            for download in downloads {
                if let Err(error) = download.result().await {
                    failed.push(error);
                }
            }
            this.update(cx, |view, cx| {
                view.status = Some(match failed.first() {
                    None => format!("Saved {count} attachments to {}", folder.display()).into(),
                    Some(error) => format!(
                        "Saved {} of {count} attachments: {error:#}",
                        count - failed.len()
                    )
                    .into(),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The attachments block of the reading pane, if the mail has any.
    pub(super) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let all = self.state.selected_attachments();
        if all.is_empty() {
            return None;
        }
        let (files, embedded): (Vec<&Attachment>, Vec<&Attachment>) =
            all.iter().partition(|attachment| !attachment.embedded);
        let previews: Vec<(Attachment, PathBuf)> = files
            .iter()
            .filter_map(|attachment| {
                let path = self.previews.get(&attachment.id)?;
                Some(((*attachment).clone(), path.clone()))
            })
            .collect();
        let total: u64 = files.iter().map(|attachment| attachment.file_size()).sum();

        let block =
            div()
                .flex()
                .flex_col()
                .gap_3()
                .when(!files.is_empty(), |block| {
                    block.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .child(match files.len() {
                                1 => format!("1 attachment · {}", format::file_size(total)),
                                n => format!("{n} attachments · {}", format::file_size(total)),
                            })
                            .when(files.len() > 1, |line| {
                                line.child(
                                    div()
                                        .id("save-all")
                                        .cursor_pointer()
                                        .text_color(theme::ACCENT)
                                        .hover(|style| style.text_color(theme::TEXT_STRONG))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_all_attachments(cx)
                                        }))
                                        .child("Save all"),
                                )
                            }),
                    )
                })
                .when(!previews.is_empty(), |block| {
                    block.child(div().flex().flex_wrap().gap_2().children(
                        previews.into_iter().map(|(attachment, path)| {
                            div()
                                .id(ElementId::NamedInteger(
                                    "preview".into(),
                                    attachment.id.0 as u64,
                                ))
                                .cursor_pointer()
                                .rounded_md()
                                .overflow_hidden()
                                .border_1()
                                .border_color(theme::BORDER)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_attachment(&attachment, cx)
                                }))
                                .child(img(path).max_h(px(180.)).max_w(px(320.)))
                        }),
                    ))
                })
                .when(!files.is_empty(), |block| {
                    block.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(files.iter().map(|attachment| self.chip(attachment, cx))),
                    )
                })
                .when(!embedded.is_empty(), |block| {
                    block.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(theme::TEXT_FAINT)
                            .child("In the text:")
                            .children(embedded.iter().map(|attachment| {
                                let attachment = (*attachment).clone();
                                div()
                                    .id(ElementId::NamedInteger(
                                        "embedded".into(),
                                        attachment.id.0 as u64,
                                    ))
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(theme::TEXT))
                                    .child(SharedString::from(attachment.name.clone()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_attachment(&attachment, cx)
                                    }))
                            })),
                    )
                });
        Some(block.into_any_element())
    }

    fn chip(&self, attachment: &Attachment, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy.contains(&attachment.id);
        let (open, save) = (attachment.clone(), attachment.clone());
        div()
            .id(ElementId::NamedInteger(
                "attachment".into(),
                attachment.id.0 as u64,
            ))
            .max_w_full()
            .min_w_0()
            .h(px(40.))
            .pl_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded_md()
            .bg(theme::INPUT_BG)
            .border_1()
            .border_color(theme::BORDER)
            .cursor_pointer()
            .hover(|style| style.border_color(theme::ACCENT))
            .on_click(cx.listener(move |this, _, _, cx| this.open_attachment(&open, cx)))
            .child(
                div()
                    .flex_none()
                    .px(px(4.))
                    .rounded(px(3.))
                    .bg(theme::KEYCAP_BG)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::TEXT_MUTED)
                    .child(kind_label(attachment)),
            )
            .child(
                div()
                    .min_w_0()
                    .max_w(px(220.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_color(theme::TEXT)
                            .child(SharedString::from(attachment.name.clone())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::TEXT_FAINT)
                            .child(if busy {
                                "Downloading…".to_string()
                            } else {
                                format::file_size(attachment.file_size())
                            }),
                    ),
            )
            .child(
                div()
                    .id(ElementId::NamedInteger(
                        "save".into(),
                        attachment.id.0 as u64,
                    ))
                    .flex_none()
                    .h_full()
                    .px_2()
                    .flex()
                    .items_center()
                    .border_l_1()
                    .border_color(theme::BORDER)
                    .text_color(theme::TEXT_MUTED)
                    .hover(|style| style.text_color(theme::TEXT_STRONG))
                    .on_click(cx.listener(move |this, _, _: &mut Window, cx| {
                        cx.stop_propagation();
                        this.save_attachment(&save, cx);
                    }))
                    .child("↓"),
            )
            .into_any_element()
    }
}

/// A short label for the kind of file.
fn kind_label(attachment: &Attachment) -> &'static str {
    let extension = attachment
        .name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_lowercase())
        .unwrap_or_default();
    match (attachment.content_type.as_str(), extension.as_str()) {
        ("application/pdf", _) | (_, "pdf") => "PDF",
        (kind, _) if kind.starts_with("image/") => "IMG",
        (_, "doc" | "docx" | "odt" | "rtf") => "DOC",
        (_, "xls" | "xlsx" | "ods" | "csv") => "XLS",
        (_, "ppt" | "pptx" | "odp") => "PPT",
        (_, "zip" | "7z" | "rar" | "gz") => "ZIP",
        ("text/calendar", _) | (_, "ics") => "ICS",
        ("message/rfc822", _) | (_, "eml") => "MAIL",
        _ if is_risky(&attachment.name) => "EXE",
        _ => "FILE",
    }
}

/// The beginning of a file, where image formats keep their size.
fn header_of(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut header = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(256 * 1024)
        .read_to_end(&mut header)
        .ok()?;
    Some(header)
}

fn downloads_folder() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

/// `folder/name`, or `name (2)`, `name (3)`… if taken on disk or in `taken`.
fn unused_path(folder: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let name = crate::models::attachment::safe_file_name(name);
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem.to_string(), format!(".{extension}")),
        _ => (name.clone(), String::new()),
    };
    let free = |path: &PathBuf| !path.exists() && !taken.contains(path);
    let first = folder.join(&name);
    if free(&first) {
        return first;
    }
    (2..)
        .map(|n| folder.join(format!("{stem} ({n}){extension}")))
        .find(free)
        .expect("some number is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_files_never_overwrite() {
        let folder = std::env::temp_dir().join(format!("blitzmail-unused-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Rechnung.pdf"), b"x").unwrap();
        let second = unused_path(&folder, "Rechnung.pdf", &[]);
        assert_eq!(second, folder.join("Rechnung (2).pdf"));
        let third = unused_path(&folder, "Rechnung.pdf", &[second]);
        assert_eq!(third, folder.join("Rechnung (3).pdf"));
        assert_eq!(unused_path(&folder, "a/b", &[]), folder.join("a_b"));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
