use eframe::egui;
use eframe::glow::HasContext;
use std::time::Instant;

struct App {
    text: String,
    clicks: u32,
    continuous: bool,
    n: u32,
    sum: f32,
    worst: f32,
    cpu_sum: f32,
    window_start: Instant,
    last: String,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let dt = ctx.input(|i| i.unstable_dt);
        self.n += 1;
        self.cpu_sum += frame.info().cpu_usage.unwrap_or(0.0);
        self.sum += dt;
        if dt > self.worst {
            self.worst = dt;
        }
        if self.window_start.elapsed().as_secs_f32() >= 2.0 {
            let secs = self.window_start.elapsed().as_secs_f32();
            self.last = format!(
                "frames {} in {:.1}s = {:.1} fps, avg dt {:.1} ms, worst dt {:.1} ms, avg egui cpu {:.1} ms",
                self.n,
                secs,
                self.n as f32 / secs,
                self.sum / self.n.max(1) as f32 * 1000.0,
                self.worst * 1000.0,
                self.cpu_sum / self.n.max(1) as f32 * 1000.0
            );
            eprintln!("STAT {}", self.last);
            self.n = 0;
            self.sum = 0.0;
            self.worst = 0.0;
            self.cpu_sum = 0.0;
            self.window_start = Instant::now();
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("MyVM Docker manager (toolkit spike)");
            ui.label(&self.last);
            ui.horizontal(|ui| {
                if ui.button("Click me").clicked() {
                    self.clicks += 1;
                }
                ui.label(format!("clicks: {}", self.clicks));
            });
            ui.text_edit_multiline(&mut self.text);
            let row_h = ui.text_style_height(&egui::TextStyle::Body) + 8.0;
            egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, row_h, 300, |ui, range| {
                for i in range {
                    ui.horizontal(|ui| {
                        ui.label(format!("container-{i:03}"));
                        ui.label("running");
                        ui.label("中文 繁體 測試");
                        let _ = ui.button("Stop");
                        let _ = ui.button("Remove");
                    });
                }
            });
        });
        if self.continuous {
            ctx.request_repaint();
        }
    }
}

fn main() -> eframe::Result {
    let continuous = std::env::var("SPIKE_CONTINUOUS").is_ok();
    eframe::run_native(
        "egui-spike",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default().with_inner_size([1000.0, 640.0]),
            vsync: std::env::var("SPIKE_NOVSYNC").is_err(),
            ..Default::default()
        },
        Box::new(move |cc| {
            if let Ok(data) = std::fs::read("/usr/share/fonts/noto/NotoSansCJK-Regular.ttc") {
                let mut fonts = egui::FontDefinitions::default();
                fonts.font_data.insert("cjk".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
                fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().push("cjk".into());
                cc.egui_ctx.set_fonts(fonts);
            }
            if let Some(gl) = cc.gl.as_ref() {
                unsafe {
                    eprintln!("GL_RENDERER {}", gl.get_parameter_string(eframe::glow::RENDERER));
                    eprintln!("GL_VERSION {}", gl.get_parameter_string(eframe::glow::VERSION));
                }
            }
            Ok(Box::new(App {
                text: String::new(),
                clicks: 0,
                continuous,
                n: 0,
                sum: 0.0,
                worst: 0.0,
                cpu_sum: 0.0,
                window_start: Instant::now(),
                last: String::new(),
            }))
        }),
    )
}
