use crate::actions::{ShowActivity, ShowDevices, ShowGraphics, ShowMemory, ShowStorage};
use crate::system::Monitor;
use crate::ui::widgets::{Card, PageHeader, Stat, page_body, page_scroll};
use crate::units::Bytes;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable, h_flex};
use gpui_kit::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription, Window, div, px,
};

pub struct OverviewPage {
    monitor: Entity<Monitor>,
    storage: Entity<super::storage::StoragePage>,
    devices: Entity<super::devices::DevicesPage>,
    system: String,
    _observer: Subscription,
}

impl OverviewPage {
    pub fn new(
        monitor: Entity<Monitor>,
        storage: Entity<super::storage::StoragePage>,
        devices: Entity<super::devices::DevicesPage>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            _observer: cx.observe(&monitor, |_, _, cx| cx.notify()),
            monitor,
            storage,
            devices,
            system: sysinfo::System::long_os_version().unwrap_or_default(),
        }
    }
}

impl Render for OverviewPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = page_body().child(PageHeader::new("Overview", self.system.clone()));
        if let Some(s) = self.monitor.read(cx).latest() {
            let mut cpu: Vec<_> = s.processes.iter().collect();
            cpu.sort_by(|a, b| b.cpu.get().total_cmp(&a.cpu.get()));
            let apps = crate::system::snapshot::group_by_app(&s.processes);
            let rates = s
                .processes
                .iter()
                .fold((Bytes::ZERO, Bytes::ZERO), |(r, w), p| {
                    (r + p.disk_read.0, w + p.disk_write.0)
                });
            let link = |id, title, action: Box<dyn gpui_kit::Action>| {
                Button::new(id)
                    .label(title)
                    .ghost()
                    .small()
                    .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
            };
            let tile = |card: Card| div().min_w(px(240.)).flex_1().child(card);
            body = body
                .child(
                    h_flex()
                        .gap_3()
                        .flex_wrap()
                        .items_start()
                        .child(tile(
                            Card::new()
                                .trailing(link(
                                    "overview-activity",
                                    "Activity",
                                    Box::new(ShowActivity),
                                ))
                                .child(Stat::new("CPU", s.cpu.total.percent().to_string()).hint(
                                    format!(
                                        "{} cores · {} thread alerts",
                                        s.cpu.cores.len(),
                                        s.thread_alerts.len()
                                    ),
                                ))
                                .children(cpu.iter().take(5).map(|p| {
                                    div().text_sm().child(format!("{}  ·  {}", p.name, p.cpu))
                                })),
                        ))
                        .child(tile(
                            Card::new()
                                .trailing(link("overview-memory", "Memory", Box::new(ShowMemory)))
                                .child(
                                    Stat::new("Memory used", s.memory.used.binary().to_string())
                                        .hint(format!("{} available", s.memory.available.binary())),
                                )
                                .children(apps.iter().take(5).map(|a| {
                                    div().text_sm().child(format!(
                                        "{}  ·  {}",
                                        a.name,
                                        a.memory.binary()
                                    ))
                                })),
                        ))
                        .child(tile(
                            Card::new()
                                .trailing(link(
                                    "overview-graphics",
                                    "Graphics",
                                    Box::new(ShowGraphics),
                                ))
                                .child(
                                    Stat::new(
                                        "GPU load",
                                        s.gpu.as_ref().and_then(|g| g.utilization).map_or_else(
                                            || "Unavailable".into(),
                                            |r| r.percent().to_string(),
                                        ),
                                    )
                                    .hint(
                                        s.gpu
                                            .as_ref()
                                            .and_then(|g| g.name.clone())
                                            .unwrap_or_default(),
                                    ),
                                ),
                        )),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .flex_wrap()
                        .items_start()
                        .child(tile(
                            Card::new()
                                .title("Network · all interfaces")
                                .child(Stat::new("Received", s.received.to_string()))
                                .child(Stat::new("Sent", s.sent.to_string())),
                        ))
                        .child(tile(
                            Card::new()
                                .trailing(link(
                                    "overview-storage",
                                    "Storage",
                                    Box::new(ShowStorage),
                                ))
                                .children(self.storage.read(cx).volumes().iter().take(3).map(|v| {
                                    div().text_sm().child(format!(
                                        "{} · {} free",
                                        v.mount_point.display(),
                                        v.available.binary()
                                    ))
                                }))
                                .child(Stat::new(
                                    "Process disk reads",
                                    crate::units::Throughput(rates.0).to_string(),
                                ))
                                .child(Stat::new(
                                    "Process disk writes",
                                    crate::units::Throughput(rates.1).to_string(),
                                )),
                        ))
                        .child(tile(
                            Card::new()
                                .trailing(link(
                                    "overview-devices",
                                    "Devices",
                                    Box::new(ShowDevices),
                                ))
                                .child(Stat::new(
                                    "Connected devices",
                                    self.devices
                                        .read(cx)
                                        .connected()
                                        .map_or_else(|| "Collecting…".into(), |n| n.to_string()),
                                ))
                                .child(Stat::new(
                                    "Power supply",
                                    s.power.clone().unwrap_or_else(|| "Unavailable".into()),
                                )),
                        )),
                );
        }
        page_scroll("overview").child(body)
    }
}
