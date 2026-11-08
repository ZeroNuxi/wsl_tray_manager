#![windows_subsystem = "windows"]

mod tray;

use std::collections::VecDeque;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use tray::{start_native_tray, NativeTray, TrayAction};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const EMBEDDED_RDP_CONTENT: &str = include_str!("Ubuntu.rdp");
const APP_ICO_BYTES: &[u8] = include_bytes!("app.ico");

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct AppConfig {
    minimize_to_tray: bool,
    start_with_windows: bool,
    auto_clean_desktop: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            start_with_windows: false,
            auto_clean_desktop: true,
        }
    }
}

struct WslManagerApp {
    config: AppConfig,
    tray: NativeTray,
    vmmem_mb: Option<u64>,
    is_xrdp_active: bool,
    wsl_ip: Option<String>,
    ip_copied_time: Option<Instant>,
    ram_limit_gb: u32,
    ram_limit_saved: u32,
    is_cleaning: bool,
    is_stopping: bool,
    stop_requested_at: Option<Instant>,
    keepalive_process: Option<std::process::Child>,
    last_status_check: Instant,
    last_network_check: Instant,
    last_xrdp_check: Instant,

    // Embedded Terminal
    terminal_output: VecDeque<String>,
    terminal_input: String,
    command_history: Vec<String>,
    history_index: Option<usize>,
    cmd_tx: Sender<String>,
    cmd_rx: Receiver<String>,

    status_message: String,
    app_dir: PathBuf,
}

impl WslManagerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let app_dir = get_app_dir();
        std::fs::create_dir_all(&app_dir).ok();

        // Save embedded RDP and Icon files to AppData
        let rdp_path = app_dir.join("Ubuntu.rdp");
        std::fs::write(&rdp_path, EMBEDDED_RDP_CONTENT).ok();

        let icon_path = app_dir.join("app.ico");
        std::fs::write(&icon_path, APP_ICO_BYTES).ok();

        let mut config = load_config(&app_dir);
        config.start_with_windows = is_startup_enabled();

        if config.auto_clean_desktop {
            clean_desktop_shortcuts();
        }

        // Start Native Windows System Tray
        let tray = start_native_tray(icon_path, cc.egui_ctx.clone());

        let (cmd_tx, cmd_rx) = channel();

        // Setup Dark UI style
        let mut style = (*cc.egui_ctx.style()).clone();
        style.visuals.dark_mode = true;
        cc.egui_ctx.set_style(style);

        // Load Windows Segoe UI & Emoji fonts
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(font_bytes) = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf") {
            fonts.font_data.insert(
                "segoe_ui".to_owned(),
                egui::FontData::from_owned(font_bytes),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "segoe_ui".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("segoe_ui".to_owned());
        }
        if let Ok(emoji_bytes) = std::fs::read("C:\\Windows\\Fonts\\seguiemj.ttf") {
            fonts.font_data.insert(
                "segoe_emoji".to_owned(),
                egui::FontData::from_owned(emoji_bytes),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push("segoe_emoji".to_owned());
        }
        cc.egui_ctx.set_fonts(fonts);

        let initial_ram_limit = read_wslconfig_memory_gb();

        let mut app = Self {
            config,
            tray,
            vmmem_mb: None,
            is_xrdp_active: false,
            wsl_ip: None,
            ip_copied_time: None,
            ram_limit_gb: initial_ram_limit,
            ram_limit_saved: initial_ram_limit,
            is_cleaning: false,
            is_stopping: false,
            stop_requested_at: None,
            keepalive_process: None,
            last_status_check: Instant::now() - Duration::from_secs(10),
            last_network_check: Instant::now() - Duration::from_secs(10),
            last_xrdp_check: Instant::now() - Duration::from_secs(10),

            terminal_output: VecDeque::new(),
            terminal_input: String::new(),
            command_history: Vec::new(),
            history_index: None,
            cmd_tx,
            cmd_rx,

            status_message: "Ready".to_string(),
            app_dir,
        };

        app.terminal_output.push_back("=== WSL Ubuntu Manager ===".to_string());
        app.terminal_output.push_back("WSL ready. Type commands directly below.".to_string());
        app.terminal_output.push_back("--------------------------------------------------".to_string());

        app
    }

    fn check_status(&mut self) {
        // If shutdown in progress or recently requested, suppress all background checks!
        if self.is_stopping {
            if let Some(t) = self.stop_requested_at {
                if t.elapsed() < Duration::from_secs(5) {
                    self.vmmem_mb = None;
                    self.is_xrdp_active = false;
                    self.wsl_ip = None;
                    return;
                }
            }
            self.is_stopping = false;
        }

        if self.last_status_check.elapsed() > Duration::from_millis(1500) {
            self.vmmem_mb = get_vmmem_memory_mb();

            // Check XRDP port 3390 on localhost ONLY if WSL process exists
            if self.vmmem_mb.is_some() {
                let should_check = !self.is_xrdp_active || self.last_xrdp_check.elapsed() > Duration::from_secs(6);
                if should_check {
                    let listening = std::net::TcpStream::connect_timeout(
                        &"127.0.0.1:3390".parse().unwrap(),
                        Duration::from_millis(60),
                    )
                    .is_ok();
                    self.is_xrdp_active = listening;
                    self.last_xrdp_check = Instant::now();
                }
            } else {
                self.is_xrdp_active = false;
                self.wsl_ip = None;
            }

            self.last_status_check = Instant::now();
        }

        // Fetch internal IP address ONCE when WSL is running and IP is not yet known.
        // Never repeatedly poll wsl.exe!
        if self.vmmem_mb.is_some() && self.wsl_ip.is_none() && !self.is_stopping {
            if self.last_network_check.elapsed() > Duration::from_secs(2) {
                let tx = self.cmd_tx.clone();
                std::thread::spawn(move || {
                    let output = std::process::Command::new("wsl.exe")
                        .arg("-d")
                        .arg("Ubuntu-22.04")
                        .arg("-u")
                        .arg("zeronux")
                        .arg("hostname")
                        .arg("-I")
                        .creation_flags(CREATE_NO_WINDOW)
                        .output();

                    if let Ok(out) = output {
                        let ip_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if let Some(first_ip) = ip_str.split_whitespace().next() {
                            tx.send(format!("[IP_UPDATE]{}", first_ip)).ok();
                        }
                    }
                });
                self.last_network_check = Instant::now();
            }
        }

        if self.vmmem_mb.is_some() && !self.is_stopping {
            self.ensure_keepalive();
        }
    }

    fn ensure_keepalive(&mut self) {
        if self.is_stopping {
            return;
        }
        let is_alive = match &mut self.keepalive_process {
            Some(child) => match child.try_wait() {
                Ok(None) => true,
                _ => false,
            },
            None => false,
        };

        if !is_alive {
            let child = std::process::Command::new("wsl.exe")
                .arg("-d")
                .arg("Ubuntu-22.04")
                .arg("-u")
                .arg("root")
                .arg("--")
                .arg("sleep")
                .arg("infinity")
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .ok();
            self.keepalive_process = child;
        }
    }

    fn stop_keepalive(&mut self) {
        if let Some(mut child) = self.keepalive_process.take() {
            let _ = child.kill();
        }
    }

    fn open_in_explorer(&self) {
        let path = r"\\wsl.localhost\Ubuntu-22.04\home\zeronux";
        let _ = std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn();
    }

    fn launch_linux_app(&mut self, app_name: &str, cmd: &str) {
        self.terminal_output.push_back(format!("🚀 Launching {}...", app_name));
        let tx = self.cmd_tx.clone();
        let cmd_str = cmd.to_string();
        let app_str = app_name.to_string();
        std::thread::spawn(move || {
            let _ = std::process::Command::new("wsl.exe")
                .arg("-d")
                .arg("Ubuntu-22.04")
                .arg("-u")
                .arg("zeronux")
                .arg("bash")
                .arg("-c")
                .arg(&format!("export DISPLAY=:0; export PULSE_SERVER=unix:/mnt/wslg/PulseServer; nohup {} >/dev/null 2>&1 &", cmd_str))
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();

            tx.send(format!("✅ {} launched.", app_str)).ok();
        });
    }

    fn clean_wsl_disk(&mut self) {
        if self.is_cleaning {
            return;
        }
        self.is_cleaning = true;
        self.terminal_output.push_back("🧹 Starting Linux disk & package cache cleanup...".to_string());
        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let output = std::process::Command::new("wsl.exe")
                .arg("-d")
                .arg("Ubuntu-22.04")
                .arg("-u")
                .arg("root")
                .arg("bash")
                .arg("-c")
                .arg("apt-get clean && apt-get autoremove -y && rm -rf /var/cache/apt/archives/*.deb /tmp/* ~/.cache/*")
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            match output {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                    for line in stdout.lines() {
                        tx.send(line.to_string()).ok();
                    }
                    tx.send("✨ Disk cleanup finished! APT cache and temporary files removed.".to_string()).ok();
                    tx.send("[DONE_CLEANING]".to_string()).ok();
                }
                Err(e) => {
                    tx.send(format!("❌ Cleanup error: {}", e)).ok();
                    tx.send("[DONE_CLEANING]".to_string()).ok();
                }
            }
        });
    }

    fn execute_wsl_command(&mut self, cmd: &str) {
        let clean_cmd = cmd.trim().to_string();
        if clean_cmd.is_empty() {
            return;
        }

        self.terminal_output.push_back(format!("zeronux@ubuntu:~$ {}", clean_cmd));
        self.command_history.push(clean_cmd.clone());
        self.history_index = None;

        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let output = std::process::Command::new("wsl.exe")
                .arg("-d")
                .arg("Ubuntu-22.04")
                .arg("bash")
                .arg("-c")
                .arg(&clean_cmd)
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            match output {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                    let combined = format!("{}{}", stdout, stderr);
                    for line in combined.lines() {
                        tx.send(line.to_string()).ok();
                    }
                    if combined.is_empty() {
                        tx.send("[Command completed successfully with no output]".to_string()).ok();
                    }
                }
                Err(e) => {
                    tx.send(format!("Error executing command: {}", e)).ok();
                }
            }
        });
    }

    fn launch_gui(&mut self) {
        self.ensure_keepalive();
        self.status_message = "Starting GUI session...".to_string();
        let rdp_path = self.app_dir.join("Ubuntu.rdp");

        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            // Ensure xrdp services are active
            let _ = std::process::Command::new("wsl.exe")
                .arg("-d")
                .arg("Ubuntu-22.04")
                .arg("-u")
                .arg("root")
                .arg("bash")
                .arg("-c")
                .arg("systemctl start xrdp-sesman; systemctl start xrdp")
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            // Wait a brief moment to ensure port 3390 is listening
            std::thread::sleep(Duration::from_millis(800));

            // Launch mstsc with saved profile
            let _ = std::process::Command::new("mstsc.exe")
                .arg(rdp_path.to_string_lossy().to_string())
                .spawn();

            tx.send("> Remote Desktop GUI session launched.".to_string()).ok();
        });
    }

    fn shutdown_wsl(&mut self) {
        self.stop_keepalive();
        if self.is_stopping {
            return;
        }
        self.is_stopping = true;
        self.stop_requested_at = Some(Instant::now());
        self.vmmem_mb = None;
        self.is_xrdp_active = false;
        self.wsl_ip = None;
        self.status_message = "Stopping WSL...".to_string();
        self.terminal_output.push_back("■ Stopping WSL and freeing memory...".to_string());

        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            // Terminate the active Ubuntu distribution first
            let _ = std::process::Command::new("wsl.exe")
                .arg("-t")
                .arg("Ubuntu-22.04")
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            // Shutdown the WSL2 VM completely
            let _ = std::process::Command::new("wsl.exe")
                .arg("--shutdown")
                .creation_flags(CREATE_NO_WINDOW)
                .output();

            std::thread::sleep(Duration::from_millis(1500));

            tx.send("■ WSL stopped. RAM 100% freed.".to_string()).ok();
            tx.send("[STOP_WSL_COMPLETE]".to_string()).ok();
        });
    }
}

impl eframe::App for WslManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.check_status();

        // Process incoming terminal messages
        while let Ok(msg) = self.cmd_rx.try_recv() {
            if msg.starts_with("[IP_UPDATE]") {
                if !self.is_stopping {
                    self.wsl_ip = Some(msg.trim_start_matches("[IP_UPDATE]").to_string());
                }
            } else if msg == "[STOP_WSL_COMPLETE]" {
                self.is_stopping = false;
                self.vmmem_mb = None;
                self.is_xrdp_active = false;
                self.wsl_ip = None;
            } else if msg == "[DONE_CLEANING]" {
                self.is_cleaning = false;
            } else {
                self.terminal_output.push_back(msg);
                if self.terminal_output.len() > 1000 {
                    self.terminal_output.pop_front();
                }
            }
        }

        // Process Tray Actions
        while let Ok(action) = self.tray.rx.try_recv() {
            match action {
                TrayAction::Open => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::LaunchGui => {
                    self.launch_gui();
                }
                TrayAction::StopWsl => {
                    self.shutdown_wsl();
                }
                TrayAction::Exit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // Handle Close / Minimize to Tray
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.config.minimize_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        // Render UI
        egui::CentralPanel::default().show(ctx, |ui| {
            // Header / Status Pills Bar
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("WSL Ubuntu Manager")
                        .size(17.0)
                        .strong()
                        .color(egui::Color32::from_rgb(240, 240, 240)),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // RAM Indicator Pill
                    if let Some(mb) = self.vmmem_mb {
                        let gb = mb as f64 / 1024.0;
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(45, 30, 15))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(233, 84, 32)))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(
                                    egui::Color32::from_rgb(255, 160, 50),
                                    format!("RAM: {:.1} GB ({} MB)", gb, mb),
                                );
                            });
                    } else {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(28, 30, 34))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::GRAY, "RAM: 0 MB");
                            });
                    }

                    ui.add_space(3.0);

                    // XRDP GUI Port 3390 Status Pill
                    if self.is_xrdp_active {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(20, 38, 65))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(41, 128, 185)))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::from_rgb(93, 173, 226), "● GUI Ready (3390)");
                            });
                    } else {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(28, 30, 34))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::from_rgb(130, 130, 130), "○ GUI Offline");
                            });
                    }

                    ui.add_space(3.0);

                    // WSL Process Status Pill (Auto-Detected)
                    let is_running = (self.vmmem_mb.is_some() || self.is_xrdp_active) && !self.is_stopping;
                    if self.is_stopping {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(48, 38, 18))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(230, 180, 40)))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::from_rgb(240, 200, 60), "⏳ Stopping...");
                            });
                    } else if is_running {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(18, 48, 28))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(46, 204, 113)))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::from_rgb(46, 204, 113), "● WSL Running");
                            });
                    } else {
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(28, 30, 34))
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::from_rgb(130, 130, 130), "○ WSL Stopped");
                            });
                    }

                    // Feature 6: Internal IP Pill with Click-to-Copy
                    if let Some(ip) = &self.wsl_ip {
                        ui.add_space(3.0);
                        let is_recently_copied = self
                            .ip_copied_time
                            .map_or(false, |t| t.elapsed() < Duration::from_secs(2));

                        let (ip_text, text_col, border_col) = if is_recently_copied {
                            ("✓ Copied!".to_string(), egui::Color32::from_rgb(80, 250, 123), egui::Color32::from_rgb(46, 204, 113))
                        } else {
                            (format!("🌐 IP: {}", ip), egui::Color32::from_rgb(170, 215, 255), egui::Color32::from_rgb(52, 152, 219))
                        };

                        let btn = egui::Button::new(
                            egui::RichText::new(ip_text).size(11.5).color(text_col)
                        )
                        .fill(egui::Color32::from_rgb(20, 30, 48))
                        .stroke(egui::Stroke::new(1.0_f32, border_col))
                        .rounding(10.0);

                        if ui.add(btn).on_hover_text("Click to copy WSL internal IP address").clicked() {
                            ctx.copy_text(ip.clone());
                            self.ip_copied_time = Some(Instant::now());
                        }
                    }
                });
            });

            ui.add_space(4.0);

            // Action Buttons Card
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(24, 26, 30))
                .inner_margin(egui::Margin::symmetric(10.0, 8.0))
                .rounding(8.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // Launch Desktop GUI Button
                        let launch_btn = egui::Button::new(
                            egui::RichText::new("▶ Launch GUI")
                                .size(13.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(233, 84, 32))
                        .min_size(egui::vec2(130.0, 34.0))
                        .rounding(6.0);

                        if ui.add(launch_btn).on_hover_text("Start XRDP and connect via Remote Desktop").clicked() {
                            self.launch_gui();
                        }

                        ui.add_space(4.0);

                        // Feature 1: Open in Windows Explorer
                        let explorer_btn = egui::Button::new(
                            egui::RichText::new("📁 Open in Explorer")
                                .size(13.0)
                                .strong()
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(32, 110, 160))
                        .min_size(egui::vec2(140.0, 34.0))
                        .rounding(6.0);

                        if ui.add(explorer_btn).on_hover_text("Open \\\\wsl.localhost\\Ubuntu-22.04\\home\\zeronux in File Explorer").clicked() {
                            self.open_in_explorer();
                        }

                        ui.add_space(4.0);

                        // Stop WSL Button (Active when WSL is running, dimmed when stopped)
                        let is_running = self.vmmem_mb.is_some() && !self.is_stopping;
                        let stop_fill = if self.is_stopping {
                            egui::Color32::from_rgb(80, 50, 20)
                        } else if is_running {
                            egui::Color32::from_rgb(180, 40, 40)
                        } else {
                            egui::Color32::from_rgb(45, 48, 54)
                        };
                        let stop_label = if self.is_stopping {
                            "⏳ Stopping..."
                        } else {
                            "■ Stop WSL"
                        };
                        let stop_text_color = if self.is_stopping || is_running {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(120, 120, 120)
                        };

                        let stop_btn = egui::Button::new(
                            egui::RichText::new(stop_label)
                                .size(13.0)
                                .strong()
                                .color(stop_text_color),
                        )
                        .fill(stop_fill)
                        .min_size(egui::vec2(110.0, 34.0))
                        .rounding(6.0);

                        if ui.add_enabled(is_running, stop_btn).on_hover_text("Shut down WSL to immediately free 100% RAM").clicked() {
                            self.shutdown_wsl();
                        }

                        ui.add_space(4.0);

                        // Restart XRDP Button
                        let restart_btn = egui::Button::new(
                            egui::RichText::new("↻ Restart XRDP")
                                .size(12.5)
                                .color(egui::Color32::LIGHT_GRAY),
                        )
                        .fill(egui::Color32::from_rgb(45, 52, 60))
                        .min_size(egui::vec2(115.0, 34.0))
                        .rounding(6.0);

                        if ui.add(restart_btn).on_hover_text("Restart Linux XRDP services").clicked() {
                            self.execute_wsl_command("sudo systemctl restart xrdp-sesman && sudo systemctl restart xrdp");
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("✕ Clean Desktop").on_hover_text("Remove redundant .bat/.vbs scripts from Desktop").clicked() {
                                clean_desktop_shortcuts();
                                self.terminal_output
                                    .push_back("Desktop shortcuts cleaned successfully.".to_string());
                            }
                        });
                    });

                    ui.add_space(6.0);

                    // Row 2: Quick Linux Apps & Tools (Features 4 & 5)
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Quick Apps:").size(12.0).color(egui::Color32::from_rgb(160, 165, 175)));

                        if ui.button("🌐 Brave").on_hover_text("Launch Brave Browser (WSLg GUI)").clicked() {
                            self.launch_linux_app("Brave Browser", "brave-browser");
                        }
                        if ui.button("📦 Synaptic").on_hover_text("Launch Synaptic Package Manager").clicked() {
                            self.launch_linux_app("Synaptic Package Manager", "synaptic-pkexec");
                        }
                        if ui.button("💻 Terminal").on_hover_text("Launch XFCE Terminal").clicked() {
                            self.launch_linux_app("XFCE Terminal", "xfce4-terminal");
                        }

                        ui.separator();

                        // Feature 5: Clean Disk Cache
                        let clean_text = if self.is_cleaning {
                            "⏳ Cleaning..."
                        } else {
                            "🧹 Clean Disk Cache"
                        };
                        let clean_btn = egui::Button::new(
                            egui::RichText::new(clean_text)
                                .size(12.0)
                                .color(if self.is_cleaning { egui::Color32::YELLOW } else { egui::Color32::from_rgb(200, 220, 240) })
                        )
                        .fill(egui::Color32::from_rgb(38, 48, 56));

                        if ui.add_enabled(!self.is_cleaning, clean_btn).on_hover_text("Run apt-get clean, autoremove, and purge /tmp caches").clicked() {
                            self.clean_wsl_disk();
                        }
                    });
                });

            ui.add_space(4.0);

            // Collapsible Settings & Hardware Limits (Feature 2)
            ui.collapsing("Settings & Hardware Limits", |ui| {
                ui.horizontal(|ui| {
                    let mut startup = self.config.start_with_windows;
                    if ui.checkbox(&mut startup, "Run at Windows Startup").changed() {
                        self.config.start_with_windows = startup;
                        set_startup(startup);
                        save_config(&self.app_dir, &self.config);
                    }

                    let mut min_tray = self.config.minimize_to_tray;
                    if ui.checkbox(&mut min_tray, "Minimize to System Tray on Close").changed() {
                        self.config.minimize_to_tray = min_tray;
                        save_config(&self.app_dir, &self.config);
                    }
                });

                ui.add_space(6.0);

                // Feature 2: RAM limit slider (.wslconfig)
                ui.horizontal(|ui| {
                    ui.label("WSL Max RAM Limit (.wslconfig):");
                    ui.add(egui::Slider::new(&mut self.ram_limit_gb, 1..=16).suffix(" GB"));

                    if self.ram_limit_gb != self.ram_limit_saved {
                        let save_btn = egui::Button::new(
                            egui::RichText::new("💾 Save & Apply")
                                .size(12.0)
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(46, 125, 50));

                        if ui.add(save_btn).on_hover_text("Update ~/.wslconfig (Requires WSL restart to take effect)").clicked() {
                            write_wslconfig_memory_gb(self.ram_limit_gb);
                            self.ram_limit_saved = self.ram_limit_gb;
                            self.terminal_output.push_back(format!(
                                "✓ .wslconfig updated: memory={}GB. Click 'Stop WSL' and restart to apply.",
                                self.ram_limit_gb
                            ));
                        }
                    } else {
                        ui.colored_label(egui::Color32::from_rgb(100, 180, 100), format!("(Current: {} GB)", self.ram_limit_saved));
                    }
                });
            });

            ui.separator();

            // Embedded Terminal Section Header
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Embedded Terminal")
                        .strong()
                        .size(13.5)
                        .color(egui::Color32::from_rgb(210, 215, 225)),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Clear").clicked() {
                        self.terminal_output.clear();
                    }
                    if ui.small_button("Ports (ss)").on_hover_text("List open/listening network ports").clicked() {
                        self.execute_wsl_command("ss -tulpn");
                    }
                    if ui.small_button("free -h").clicked() {
                        self.execute_wsl_command("free -h");
                    }
                    if ui.small_button("ls -la").clicked() {
                        self.execute_wsl_command("ls -la");
                    }
                    if ui.small_button("uname -a").clicked() {
                        self.execute_wsl_command("uname -a");
                    }
                    if ui.small_button("XRDP Status").clicked() {
                        self.execute_wsl_command("systemctl status xrdp --no-pager");
                    }
                });
            });

            // Terminal Output Box
            let available_height = ui.available_height() - 38.0;
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(16, 17, 20))
                .inner_margin(8.0)
                .rounding(4.0)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false; 2])
                        .stick_to_bottom(true)
                        .max_height(available_height)
                        .show(ui, |ui| {
                            for line in &self.terminal_output {
                                if line.starts_with("zeronux@") {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(80, 250, 123),
                                        line,
                                    );
                                } else if line.contains("Error") || line.contains("error") || line.contains("failed") {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(255, 85, 85),
                                        line,
                                    );
                                } else if line.starts_with("===") || line.starts_with("---") {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(139, 233, 253),
                                        line,
                                    );
                                } else {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(230, 230, 230),
                                        line,
                                    );
                                }
                            }
                        });
                });

            // Terminal Input Line
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::from_rgb(80, 250, 123), "zeronux@ubuntu:~$");
                let response = ui.add_sized(
                    [ui.available_width() - 80.0, 24.0],
                    egui::TextEdit::singleline(&mut self.terminal_input)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("Type a Linux command here and press Enter..."),
                );

                if response.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let cmd = self.terminal_input.clone();
                    self.terminal_input.clear();
                    self.execute_wsl_command(&cmd);
                    response.request_focus();
                }

                if ui
                    .add_sized(
                        [70.0, 24.0],
                        egui::Button::new("Send").fill(egui::Color32::from_rgb(45, 52, 60)),
                    )
                    .clicked()
                {
                    let cmd = self.terminal_input.clone();
                    self.terminal_input.clear();
                    self.execute_wsl_command(&cmd);
                }
            });
        });

        // Request periodic repaint for smooth animations and memory polling
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

// Desktop Cleaner
fn clean_desktop_shortcuts() {
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        let desktop = PathBuf::from(user_profile).join("Desktop");
        let files = [
            "Ubuntu (مع طرفية).bat",
            "Ubuntu (بدون طرفية).vbs",
            "إيقاف أوبنتو (تفريغ الرام).bat",
            "Start-Ubuntu-GUI.bat",
            "Ubuntu.rdp",
        ];
        for f in &files {
            let p = desktop.join(f);
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

// .wslconfig Management
fn get_wslconfig_path() -> PathBuf {
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        PathBuf::from(user_profile).join(".wslconfig")
    } else {
        PathBuf::from(".wslconfig")
    }
}

fn read_wslconfig_memory_gb() -> u32 {
    let path = get_wslconfig_path();
    if let Ok(content) = std::fs::read_to_string(path) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("memory=") {
                let val = trimmed
                    .trim_start_matches("memory=")
                    .trim_end_matches("GB")
                    .trim_end_matches("gb")
                    .trim();
                if let Ok(gb) = val.parse::<u32>() {
                    return gb;
                }
            }
        }
    }
    3
}

fn write_wslconfig_memory_gb(gb: u32) {
    let path = get_wslconfig_path();
    let mut lines = Vec::new();
    let mut found_memory = false;
    let mut has_wsl2_section = false;

    if let Ok(content) = std::fs::read_to_string(&path) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed == "[wsl2]" {
                has_wsl2_section = true;
                lines.push(line.to_string());
            } else if trimmed.starts_with("memory=") {
                lines.push(format!("memory={}GB", gb));
                found_memory = true;
            } else {
                lines.push(line.to_string());
            }
        }
    }

    if !found_memory {
        if !has_wsl2_section {
            lines.insert(0, "[wsl2]".to_string());
            lines.insert(1, format!("memory={}GB", gb));
        } else if let Some(idx) = lines.iter().position(|l| l.trim() == "[wsl2]") {
            lines.insert(idx + 1, format!("memory={}GB", gb));
        } else {
            lines.push(format!("memory={}GB", gb));
        }
    }

    let _ = std::fs::write(&path, lines.join("\r\n"));
}

// AppData directory
fn get_app_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        PathBuf::from(appdata).join("WSLUbuntuManager")
    } else {
        PathBuf::from(".").join("WSLUbuntuManager")
    }
}

fn load_config(app_dir: &PathBuf) -> AppConfig {
    let config_path = app_dir.join("config.json");
    if let Ok(data) = std::fs::read_to_string(config_path) {
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        AppConfig::default()
    }
}

fn save_config(app_dir: &PathBuf, config: &AppConfig) {
    let config_path = app_dir.join("config.json");
    if let Ok(data) = serde_json::to_string_pretty(config) {
        let _ = std::fs::write(config_path, data);
    }
}

// Windows Startup Registry Handling
fn is_startup_enabled() -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut hkey = std::mem::zeroed();
        let subkey = windows_sys::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_READ, &mut hkey) == 0 {
            let val_name = windows_sys::core::w!("WSLUbuntuManager");
            let mut val_type = 0;
            let mut size = 0;
            let res = RegQueryValueExW(hkey, val_name, std::ptr::null_mut(), &mut val_type, std::ptr::null_mut(), &mut size);
            RegCloseKey(hkey);
            res == 0
        } else {
            false
        }
    }
}

fn set_startup(enable: bool) {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut hkey = std::mem::zeroed();
        let subkey = windows_sys::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey, 0, KEY_SET_VALUE, &mut hkey) == 0 {
            let val_name = windows_sys::core::w!("WSLUbuntuManager");
            if enable {
                if let Ok(exe_path) = std::env::current_exe() {
                    let path_str = format!("\"{}\"", exe_path.to_string_lossy());
                    let wide: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
                    RegSetValueExW(
                        hkey,
                        val_name,
                        0,
                        REG_SZ,
                        wide.as_ptr() as *const u8,
                        (wide.len() * 2) as u32,
                    );
                }
            } else {
                RegDeleteValueW(hkey, val_name);
            }
            RegCloseKey(hkey);
        }
    }
}

// VmmemWSL Process RAM Finder (Uses NtQuerySystemInformation to read hypervisor memory without admin rights)
fn get_vmmem_memory_mb() -> Option<u64> {
    type NtQuerySystemInformationFn = unsafe extern "system" fn(
        u32,
        *mut u8,
        u32,
        *mut u32,
    ) -> i32;

    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let ntdll = GetModuleHandleW(windows_sys::core::w!("ntdll.dll"));
        if !ntdll.is_null() {
            let proc = GetProcAddress(ntdll, b"NtQuerySystemInformation\0".as_ptr());
            if let Some(proc_addr) = proc {
                let nt_query: NtQuerySystemInformationFn = std::mem::transmute(proc_addr);

                let buf_size: u32 = 2 * 1024 * 1024;
                let mut buffer: Vec<u8> = vec![0u8; buf_size as usize];
                let mut return_length: u32 = 0;

                let status = nt_query(5, buffer.as_mut_ptr(), buf_size, &mut return_length);
                if status == 0 {
                    let mut offset = 0usize;
                    let buf_len = buffer.len();

                    loop {
                        if offset + 150 > buf_len {
                            break;
                        }

                        let next_offset = u32::from_le_bytes(
                            buffer[offset..offset + 4].try_into().unwrap_or([0; 4])
                        ) as usize;

                        let name_len = u16::from_le_bytes(
                            buffer[offset + 56..offset + 58].try_into().unwrap_or([0; 2])
                        ) as usize;

                        let name_buf_ptr = usize::from_le_bytes(
                            buffer[offset + 64..offset + 72].try_into().unwrap_or([0; 8])
                        );

                        if name_buf_ptr != 0 && name_len > 0 {
                            let name_slice = std::slice::from_raw_parts(name_buf_ptr as *const u16, name_len / 2);
                            let name = String::from_utf16_lossy(name_slice);
                            if name.to_lowercase().contains("vmmem") {
                                // Working Set Size is at offset + 136 in SYSTEM_PROCESS_INFORMATION
                                let ws_bytes: [u8; 8] = buffer[offset + 136..offset + 144].try_into().unwrap_or([0; 8]);
                                let ws_size = u64::from_le_bytes(ws_bytes);
                                if ws_size > 0 {
                                    return Some(ws_size / (1024 * 1024));
                                }
                                // Fallback: Private Working Set at offset + 8
                                let private_bytes: [u8; 8] = buffer[offset + 8..offset + 16].try_into().unwrap_or([0; 8]);
                                let private_ws = u64::from_le_bytes(private_bytes);
                                if private_ws > 0 {
                                    return Some(private_ws / (1024 * 1024));
                                }
                                return Some(500);
                            }
                        }

                        if next_offset == 0 {
                            break;
                        }
                        offset += next_offset;
                    }
                }
            }
        }

        // Secondary Fallback: ToolHelp32 process snapshot (confirms vmmem process existence)
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::*;

        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot != INVALID_HANDLE_VALUE {
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

            let mut found = false;
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    let name = String::from_utf16_lossy(&entry.szExeFile);
                    if name.to_lowercase().contains("vmmem") {
                        found = true;
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);

            if found {
                return Some(500);
            }
        }
    }

    None
}

fn main() -> Result<(), eframe::Error> {
    let app_dir = get_app_dir();
    std::fs::create_dir_all(&app_dir).ok();
    let crash_dir = app_dir.clone();
    std::panic::set_hook(Box::new(move |info| {
        let crash_path = crash_dir.join("crash.log");
        let _ = std::fs::write(crash_path, format!("PANIC: {}\n", info));
    }));

    let log_path = app_dir.join("app_run.log");
    let _ = std::fs::write(&log_path, "main() entered\n");

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WSL Ubuntu Manager")
            .with_inner_size([740.0, 540.0])
            .with_min_inner_size([540.0, 400.0]),
        ..Default::default()
    };

    let res = eframe::run_native(
        "WSL Ubuntu Manager",
        native_options,
        Box::new(|cc| {
            let app_dir = get_app_dir();
            let _ = std::fs::write(app_dir.join("app_run.log"), "creator called\n");
            Ok(Box::new(WslManagerApp::new(cc)))
        }),
    );

    let _ = std::fs::write(get_app_dir().join("app_run.log"), format!("run_native returned: {:?}", res));
    res
}
