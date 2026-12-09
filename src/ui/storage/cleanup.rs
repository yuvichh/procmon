use crate::storage::cleanup::{self, Candidate};
use crate::ui::widgets::Card;
use crate::units::Bytes;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::{Sizable, WindowExt, h_flex};
use gpui_kit::{AppContext as _, Context, IntoElement, ParentElement, Render, Styled, Window, div};

#[derive(Default)]
pub struct Cleanup {
    files: Vec<Candidate>,
    message: String,
    busy: bool,
    limit: usize,
}

impl Cleanup {
    fn scan(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.files.clear();
        self.message = "Looking for old files…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let files = cx.background_spawn(async { cleanup::scan() }).await;
            this.update(cx, |this, cx| {
                this.busy = false;
                let size: Bytes = files.iter().map(|f| f.size).sum();
                this.message = format!("{} files · {} to review", files.len(), size.binary());
                this.files = files;
                this.limit = 20;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn review(&self, file: Candidate, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let file = file.clone();
            dialog
                .title("Move this file to the Trash?")
                .description(file.path.display().to_string())
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Move to Trash")
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    let file = file.clone();
                    view.update(cx, |this, cx| {
                        if this.busy {
                            return;
                        }
                        this.busy = true;
                        cx.notify();
                        cx.spawn(async move |this, cx| {
                            let path = file.path.clone();
                            let result = cx.background_spawn(async move { file.trash() }).await;
                            this.update(cx, |this, cx| {
                                this.busy = false;
                                this.message = match result {
                                    Ok(()) => {
                                        this.files.retain(|f| f.path != path);
                                        "Moved to Trash.".into()
                                    }
                                    Err(e) => e,
                                };
                                cx.notify();
                            })
                            .ok();
                        })
                        .detach();
                    })
                    .ok();
                    true
                })
        });
    }
}
impl Render for Cleanup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut card = Card::new().title("Clean up old files").trailing(
            Button::new("cleanup-scan")
                .label("Scan for cleanup")
                .outline()
                .small()
                .loading(self.busy)
                .on_click(cx.listener(|this, _, _, cx| this.scan(cx))),
        );
        #[cfg(target_os = "linux")]
        {
            card = card.child(
                Button::new("open-trash")
                    .label("Review Trash…")
                    .small()
                    .ghost()
                    .on_click(|_, _, cx| cx.open_url("trash:///")),
            );
        }
        #[cfg(windows)]
        {
            card = card.child(
                Button::new("open-recycle-bin")
                    .label("Review Recycle Bin…")
                    .small()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Err(e) = crate::windows_shell::open_recycle_bin() {
                            this.message = e;
                            cx.notify();
                        }
                    })),
            );
        }
        if !self.message.is_empty() {
            card = card.child(div().text_sm().child(self.message.clone()));
        }
        for (i, f) in self.files.iter().take(self.limit).enumerate() {
            let file = f.clone();
            card = card.child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(format!(
                        "{} · {}",
                        f.category,
                        f.path.display()
                    )))
                    .child(f.size.binary().to_string())
                    .child(
                        Button::new(("cleanup-file", i))
                            .label("Trash…")
                            .small()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review(file.clone(), window, cx)
                            })),
                    ),
            );
        }
        if self.files.len() > self.limit {
            card = card.child(
                Button::new("cleanup-more")
                    .label("Show more")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.limit += 20;
                        cx.notify();
                    })),
            );
        }
        card
    }
}
