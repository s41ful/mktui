use anyhow::anyhow;
use Constraint::{Fill, Length, Min, Percentage};
use std::{fmt::format, io::{self, Cursor}, num::NonZeroU16, result::Result::Ok};
use russh::{keys::{PublicKeyOrCertificate}, client};
use std::path::PathBuf;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use mndp_rs::{Device, Listener, MndpError};
use ratatui::{
    layout::{Constraint, Direction, Layout, Margin, Rect, Position},
    text::{Line, Span},
    backend::CrosstermBackend,
    widgets::{ Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, Cell, Row, TableState, Table,
        ScrollbarOrientation, ScrollbarState,
    },
    Frame, Terminal,
};
use std::sync::{Arc, Mutex};
use tokio::time::{self, Duration};
use tui_input::{
    Input,
    backend::crossterm::EventHandler
};

use crate::ui::theme::{Theme, ThemePicker};
pub mod ui;

#[derive(Clone, Debug, PartialEq)]
enum InputState {
    Normal,
    Login,
    SSH,
    Filtering
}

#[derive(Clone, Debug)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: Option<String>,
    /// Private key to authenticate with, instead of a password.
    pub key_path: Option<PathBuf>,
    /// Passphrase for that key, when it is encrypted and one has been collected already.
    pub key_passphrase: Option<String>,
    /// `known_hosts` file to verify against. Defaults to `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: "192.168.88.1".to_string(),
            port: 22,
            user: "admin".to_string(),
            pass: None,
            key_path: None,
            key_passphrase: None,
            known_hosts: None,
        }
    }
}

pub struct SshHandler {
    host: String,
    port: u16,
}

impl client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        Ok(true)
    }
}

#[derive(Clone)]
struct RouterClient {
    pub config: SshConfig,
    pub is_connected: Arc<tokio::sync::Mutex<bool>>,
    pub session: Arc<tokio::sync::Mutex<Option<client::Handle<SshHandler>>>>,
    pub channel: Arc<tokio::sync::Mutex<Option<russh::Channel<client::Msg>>>>,
}

impl RouterClient {
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            is_connected: Arc::new(tokio::sync::Mutex::new(false)),
            session: Arc::new(tokio::sync::Mutex::new(None)),
            channel: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub async fn connect(&self) -> anyhow::Result<()> {
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(60)),
            gex: client::GexParams::new(2048, 3072, 8192)?,
            preferred: russh::Preferred { 
                mac: std::borrow::Cow::Owned(vec![
                    russh::mac::HMAC_SHA1,
                ]),
                ..Default::default()
            },
            ..Default::default()
        });

        let addr = format!("{}:{}", self.config.host, self.config.port);
        let handler = SshHandler {
            host: self.config.host.clone(),
            port: self.config.port,
        };

        let connected = tokio::time::timeout(
            Duration::from_secs(10),
            client::connect(config, addr.as_str(), handler),
        )
        .await
        .map_err(|_| anyhow!("SSH connection to {addr} timed out"))?;

        let mut handle = match connected {
            Ok(handler) => handler,
            Err(err) => return Err(anyhow!(err))
        };

        let pass = self.config.pass.as_deref().unwrap_or("");
        let auth_res = handle.authenticate_password(&self.config.user, pass).await?;

        if !auth_res.success() {
            let method = match &self.config.key_path {
                Some(path) => format!("key {}", path.display()),
                None => "password".to_string(),
            };
            return Err(anyhow!(
                "SSH authentication failed for user '{}' at {addr} using {method}",
                self.config.user
            ));
        };

        *self.is_connected.lock().await = true;
        // *self.is_connected.lock() = true;
        let channel = handle.channel_open_session().await?;
        channel.request_pty(false, "xterm", 80, 24, 0, 0, &[]).await?;
        channel.request_shell(true).await?;
        *self.session.lock().await = Some(handle);
        *self.channel.lock().await = Some(channel);

        // self.channel = Arc::new(Mutex::new(Some(channel)));

        Ok(())
    }

    // pub async fn disconnect(&mut self) -> anyhow::Result<()> {
    //     // how to close this channel?
    //     let channel = self.channel.lock().await;
    //     let session = self.session.lock().await;
    //     // if channel.is_some() {
    //     //     channel.unwrap().exit_status
    //     // }
    //     if session.is_some() {
    //         // session.iter().clone().disconnect(russh::Disconnect::ByApplication, "", "");
    //         // *session.unwrap().disconnect(, description, language_tag)
    //     };
    //     // if self.session.lock().await.is_some() {
    //     //     self.session.lock().await.disconnect(russh::Disconnect::ByApplication, "", "").await;
    //     // };
    //     Ok(())
    // }
}

struct App {
    state: AppState,
    list_input: [Arc<Mutex<Input>>; 3],
    index_input: usize,
    current_input: Arc<Mutex<Input>>,
    input_mode: bool,
    input_state: InputState,
    client: RouterClient,
    table_state: TableState,
    list_state: ListState,
    list_items: Vec<&'static str>,
    mndp_listener: Listener,
    devices: Vec<Device>,
    theme_picker: Option<ThemePicker>,
    theme: Theme,
    ssh_visible: bool,
    ssh_parser: vt100::Parser,
    ssh_log: Vec<String>,
    status_bar: String,
}

enum AppState {
    Login,
    Main,
    Detail,
}

impl App {
    fn new() -> App {
        let mut state = TableState::default();
        let mut list_state = ListState::default();
        state.select(Some(0));
        list_state.select(Some(0));

        let address_input = Arc::new(Mutex::new(Input::default()));
        let username_input = Arc::new(Mutex::new(Input::default()));
        let password_input = Arc::new(Mutex::new(Input::default()));

        let list_items = vec![
            "/caps-man",
            "/console",
            "/ip",
            "/ipv6",
            "/interface",
            "/user",
            "/system",
            "/tool",
        ];

        App {
            state: AppState::Login,
            table_state: state,
            list_state: list_state,
            list_items: list_items,
            current_input: Arc::clone(&address_input),
            client: RouterClient::new(SshConfig::default()),
            list_input: [
                Arc::clone(&address_input),
                Arc::clone(&username_input),
                Arc::clone(&password_input),
            ],
            index_input: 0,
            input_mode: false,
            input_state: InputState::Normal,
            mndp_listener: Listener::new(mndp_rs::MndpConfig {
                interface: None,
                timeout: Duration::from_secs(100),
            })
            .expect("creating mndp Listener error "),
            devices: Vec::new(),
            theme: Theme::winbox_dark(),
            theme_picker: None,
            status_bar: String::from("Listening from 0.0.0.0:5678"),
            ssh_visible: true,
            ssh_log: Vec::new(),
            ssh_parser: vt100::Parser::default(),
        }
    }

    pub fn select_host(&mut self) -> std::io::Result<()> {
        if self.table_state.selected().is_some_and(|x| x > 0 && x < self.devices.len()) {
            let selected = self.table_state.selected().unwrap();
            let mut host = self.list_input[0].lock().map_err(|err| std::io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            *host = host.clone().with_value(self.devices[selected].ipv4_address.to_string());
        }

        Ok(())
    }

    pub fn next(&mut self) -> std::io::Result<()> {
        self.table_state.select_next();
        self.select_host()
    }

    pub fn prev(&mut self) -> std::io::Result<()> {
        self.table_state.select_previous();
        self.select_host()
    }

    fn next_input(&mut self) {
        if self.index_input < 2 {
            self.index_input += 1;
            self.current_input = Arc::clone(&self.list_input[self.index_input])
        }
    }

    fn prev_input(&mut self) {
        if self.index_input > 0 {
            self.index_input -= 1;
            self.current_input = Arc::clone(&self.list_input[self.index_input])
        }
    }

    fn new_input_widget(input_value: &str, visual_scroll: usize) -> Paragraph<'_> {
        Paragraph::new(input_value)
            .scroll((0, visual_scroll as u16))
            .block(Block::default().borders(Borders::ALL))
    }

    async fn connect_to(&mut self, host: String, username: String, password: String) -> std::io::Result<()> {
        self.status_bar = format!("Connecting to: {host}");
        self.client.config = SshConfig {
            user: username,
            host: host.clone(),
            pass: Some(password),
            ..Default::default()
        };

        match self.client.connect().await {
            Ok(()) => {
                self.status_bar = format!("Connected to: {host} via SSH");
                self.mndp_listener.stop_ctrl.store(true, std::sync::atomic::Ordering::SeqCst);
            },
            Err(err) => {
                self.status_bar = format!("{}", err);
                return Ok(())
            }
        }

        self.state = AppState::Main;

        Ok(())
    }

    async fn handle_input_mode(&mut self) -> std::io::Result<()> {
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                match self.input_state {
                    InputState::Login => {
                        match key.code {
                            KeyCode::Enter => {
                                self.input_mode = false;
                                let host = String::from(self.list_input[0].lock().unwrap().value());
                                let username = String::from(self.list_input[1].lock().unwrap().value()); 
                                let password = String::from(self.list_input[2].lock().unwrap().value());

                                if host != "" && username != "" {
                                    self.connect_to(host, username, password).await?
                                } else {
                                    self.status_bar = "Error IP Address and username can't be empty".to_string();
                                    return Ok(())
                                }
                            }
                            KeyCode::Esc => {
                                self.input_mode = false;
                            }
                            KeyCode::Tab | KeyCode::Down => {
                                self.next_input();
                            }
                            KeyCode::Up => {
                                self.prev_input();
                            }
                            _ => {
                                let mut current_input = self.current_input.lock().unwrap();
                                current_input.handle_event(&Event::Key(key));
                            }
                        }
                    },
                    InputState::SSH => {
                        let mut channel = self.client.channel.lock().await;
                        if channel.is_some() {
                            match (key.code, key.modifiers) {
                                (KeyCode::Esc, _) => {
                                    self.input_state = InputState::Normal;
                                    self.input_mode = false;
                                }
                                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(b"\x03".to_vec())).await;
                                }
                                (KeyCode::Enter, _) => {
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(b"\r".to_vec())).await;
                                }
                                (KeyCode::Backspace, _) => {
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(b"\x7f".to_vec())).await;
                                }
                                (KeyCode::Tab, _) => {
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(b"\t".to_vec())).await;
                                }
                                (KeyCode::Up, _) => {
                                    let _ = channel.as_mut().unwrap().exec(true, b"/ip addr p".to_vec());
                                    // let _ = channel.as_mut().unwrap().data(Cursor::new(b"\x1b[A".to_vec())).await;
                                }
                                (KeyCode::Down, _) => {
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(b"\x1b[B".to_vec())).await;
                                }
                                (KeyCode::Char(c), _) => {
                                    let mut buf = [0u8; 4];
                                    let bytes = c.encode_utf8(&mut buf).as_bytes().to_vec();
                                    let _ = channel.as_mut().unwrap().data(Cursor::new(bytes)).await;
                                }
                                _ => {}
                            }
                        } else { {} }
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    async fn handle_login_event_code(&mut self, code: KeyCode) -> std::io::Result<bool> {
        // if self.input_mode {
        //     self.status_bar = format!("IT IS INPUT MODE!!!! and InputState = {:?}", self.input_state);
        //     // if event::poll(Duration::from_millis(50))? {
        //     let _ = self.handle_input_mode().await?;
        //     // }
        //
        //     Ok(false)
        // } else {
        match code {
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Char('i') => {
                self.input_mode = true;
                self.input_state = InputState::Login;
            },
            KeyCode::Down | KeyCode::Char('j') => self.next()?,
            KeyCode::Up | KeyCode::Char('k') => self.prev()?,
            // KeyCode::Char('m') => self.state = AppState::Main,
            // handle other key events
            _ => {}
        }
        Ok(false)
            // }
    }

    fn handle_main_event_code(&mut self, code: KeyCode) -> std::io::Result<bool> {
        match code {
            KeyCode::Char('g') => self.list_state.select_first(),
            KeyCode::Char('G') => self.list_state.select_last(),
            KeyCode::Down | KeyCode::Char('j') => self.list_state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.list_state.select_previous(),
            KeyCode::Char('b') => self.state = AppState::Login,
            KeyCode::Char(':') => {
                self.input_mode = true;
                self.input_state = InputState::SSH;
            },
            _ => {}
        }

        Ok(false)
    }

    pub async fn handle_events(&mut self) -> std::io::Result<bool> {
        if self.input_mode {
            let _ = self.handle_input_mode().await?;
            Ok(false)
        } else {
            match event::read()? {
                Event::Key(key) => {
                    // Windows reports both press and release for every keystroke; without
                    // this each key would act twice.
                    if key.kind != KeyEventKind::Press {
                        return Ok(false);
                    } 

                    match (key.code, key.modifiers) {
                        (KeyCode::Char('t'), _) => { self.open_theme_picker() }
                        (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                            self.mndp_listener.stop_ctrl.store(true, std::sync::atomic::Ordering::SeqCst);
                            return Ok(true)
                        }
                        _ => {
                            if self.theme_picker.is_some() {
                                match (key.code, key.modifiers) {
                                    (KeyCode::Esc, _) => self.cancel_theme(),
                                    (KeyCode::Enter, _) => self.confirm_theme(),
                                    (KeyCode::Char('p'), KeyModifiers::CONTROL) | 
                                        (KeyCode::Up, _) => self.theme_picker_move(-1),
                                        (KeyCode::Char('n'), KeyModifiers::CONTROL) | 
                                            (KeyCode::Down, _) => self.theme_picker_move(1),
                                            (KeyCode::PageUp, _) => self.theme_picker_move(-10),
                                            (KeyCode::PageDown, _) => self.theme_picker_move(10),
                                            (KeyCode::Home, _) => self.theme_picker_move(isize::MIN / 2),
                                            (KeyCode::End, _) => self.theme_picker_move(isize::MAX / 2),
                                            (KeyCode::Backspace, _) => {
                                                self.theme_picker_edit_query(|q| {
                                                    q.pop();
                                                });
                                            }
                                    (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => {
                                        self.theme_picker_edit_query(|q| q.push(c));
                                    }
                                    _ => {}
                                }

                                return Ok(false)
                            }

                            match self.state {
                                AppState::Main => return self.handle_main_event_code(key.code),
                                AppState::Login => return self.handle_login_event_code(key.code).await,
                                AppState::Detail => return Ok(false),
                            }
                        }
                    }

                    return Ok(false)
                }
                Event::Resize(cols, rows) => {
                    let area = Rect::new(0, 0, rows, cols);
                    let vertical = Layout::vertical([Length(1), Min(0), Length(1)]);
                    let [_, main_area, _] = vertical.areas(area);
                    let horizontal = Layout::horizontal([Fill(1), Fill(2)]);
                    let [_, config_area] = horizontal.areas(main_area);
                    let [_, ssh_area] = Layout::vertical([Fill(2), Fill(1)]).areas(config_area);
                    let mut channel = self.client.channel.lock().await;
                    let handle = channel
                        .as_mut()
                        .ok_or_else(|| std::io::Error::new(io::ErrorKind::NotConnected,"SSH session is not initialised"))?;

                    let res = handle.window_change(ssh_area.width.into(), (ssh_area.height - 2).into(), 0, 0).await;
                    if let Err(err) = res {
                        self.status_bar = err.to_string()
                    } else {
                        self.status_bar = format!("Resizing terminal to: {}:{}", ssh_area.width, ssh_area.height)
                    }

                    Ok(false)
                }
                _ => { Ok(false) }
            }
        }
    }

    fn render_dashboard(&mut self, f: &mut Frame) {
        let area = f.area();
        let vertical = Layout::vertical([Length(1), Min(0), Length(1)]);
        let [title_area, main_area, status_area] = vertical.areas(area);
        let horizontal = Layout::horizontal([Fill(1), Fill(2)]);
        let [list_area, config_area] = horizontal.areas(main_area);

        let list_widget = List::new(self.list_items.clone())
            .highlight_style(self.theme.selected_row)
            .style(self.theme.border)
            .block(
                Block::default()
                .borders(Borders::ALL)
                .title("List configuration"),
            )
            .highlight_symbol(" > ");

        f.render_widget(
            Paragraph::new(format!("mktui v0.1.0 - {} via {}:{}", self.client.config.user, self.client.config.host, self.client.config.port)).style(self.theme.title),
            title_area,
        );
        f.render_widget(Paragraph::new(String::from(&self.status_bar)), status_area);

        // Render list_state
        f.render_stateful_widget(list_widget, list_area, &mut self.list_state);

        if self.ssh_visible {
            let [config_area, ssh_area] = Layout::vertical([Fill(2), Fill(1)]).areas(config_area);
            f.render_widget(Block::bordered().style(self.theme.border), config_area);
            self.status_bar = format!("Inital ssh_area: width={}, height={}", ssh_area.width, ssh_area.height);

            self.ssh_parser.set_size(NonZeroU16::new(ssh_area.height - 2).unwrap(), NonZeroU16::new(ssh_area.width).unwrap());

            let screen = self.ssh_parser.screen();
            let content = screen.contents();

            let border = if self.input_state == InputState::SSH { self.theme.border_focus } else { self.theme.border };
            let terminal_view = Paragraph::new(content)
                .block(Block::bordered().style(border).title(" RouterOS SSH Terminal "));

            f.render_widget(terminal_view, ssh_area);

            if matches!(self.input_state, InputState::SSH) && !screen.hide_cursor() {
                let (row, col) = screen.cursor_position();

                let cursor_x = ssh_area.x + 1 + col;
                let cursor_y = ssh_area.y + 1 + row;

                if cursor_x < ssh_area.x + ssh_area.width.saturating_sub(1)
                    && cursor_y < ssh_area.y + ssh_area.height.saturating_sub(1)
                {
                    f.set_cursor_position((cursor_x, cursor_y));
                }
            }
        } else {
            f.render_widget(Block::bordered().style(self.theme.border), config_area);
        }
    }

    fn render_login(&mut self, f: &mut Frame) {
        let area = f.area();
        let vertical = Layout::vertical([Length(1), Min(0), Length(1)]);
        let [title_area, main_area, status_area] = vertical.areas(area);
        let vertical2 = Layout::vertical([Fill(1), Fill(2)]);
        let [top_area, bottom_area] = vertical2.areas(main_area);
        let input_vertical = Layout::vertical([Length(3); 3]).margin(2);

        let top_area_style = if self.input_mode {
            self.theme.border_focus
        } else {
            self.theme.border
        };

        let bottom_area_style = if !self.input_mode {
            self.theme.border_focus
        } else {
            self.theme.border
        };

        let [message_input_area, input_area] =
            Layout::horizontal([Percentage(20), Fill(1)]).areas(top_area);
        let [message_input_area] = Layout::vertical([Fill(1)])
            .margin(1)
            .areas(message_input_area);

        let [
            message_address_area,
            message_username_area,
            message_password_area,
        ] = input_vertical.areas(message_input_area);

        let [input_address_area, input_username_area, input_password_area] =
            input_vertical.areas(input_area);

        let width = input_address_area.width;

        let [ref_address_input, ref_username_input, ref_password_input] =
            self.list_input.each_ref().map(|arc| arc.lock().unwrap());

        let address_scroll = ref_address_input.visual_scroll(width as usize);
        let username_scroll = ref_username_input.visual_scroll(width as usize);
        let password_scroll = ref_password_input.visual_scroll(width as usize);

        let message_address_input = Paragraph::new("MAC/IP Address\t:");
        let message_username_input = Paragraph::new("Username\t:");
        let message_password_input = Paragraph::new("Password\t:");

        let address_input = App::new_input_widget(ref_address_input.value(), address_scroll);
        let username_input = App::new_input_widget(ref_username_input.value(), username_scroll);
        let password_input = App::new_input_widget(ref_password_input.value(), password_scroll);

        // Header component for mikrotik discovery
        let header = Row::new(vec![
            "MAC",
            "IP",
            "Identity",
            "Version",
            "Interface",
            "Uptime",
            "ID",
            "Board",
        ])
            .style(self.theme.header_cell)
            .height(1);

        let rows: Vec<Row> = self
            .devices
            .iter()
            .map(|device| {
                let mut cells: Vec<Cell> = vec![];

                let uptime = device.uptime.as_secs();
                let uptime_readable: String;

                if uptime < 86400 {
                    if uptime % 86400 / 3600 == 0 {
                        uptime_readable = format!("{}m", uptime % 86400 % 3600)
                    } else {
                        uptime_readable = format!("{}h{}m", uptime % 86400 / 3600, uptime % 86400 % 3600 / 60)
                    }
                } else {
                    uptime_readable = format!("{}d{}h{}m", uptime / 86400, uptime % 86400 / 3600, uptime % 86400 % 3600 / 60)
                }

                cells.push(Cell::from(device.mac_address.to_string()));
                cells.push(Cell::from(device.ipv4_address.to_string()));
                cells.push(Cell::from(String::from(&device.identity)));
                cells.push(Cell::from(String::from(&device.version)));
                cells.push(Cell::from(String::from(&device.interface_name)));
                cells.push(Cell::from(uptime_readable));
                cells.push(Cell::from(String::from(&device.software_id)));
                cells.push(Cell::from(String::from(&device.board)));

                Row::new(cells).height(1)
            })
        .collect();

        let widths = [
            Constraint::Length(20),
            Constraint::Length(15),
            Constraint::Length(25),
            Constraint::Length(20),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Length(10),
        ];

        let table = Table::new(rows, widths)
            .header(header)
            .block(
                Block::default()
                .borders(Borders::ALL)
                .border_style(bottom_area_style)
                .title("List Devices"),
            )
            .row_highlight_style(self.theme.selected_row)
            .highlight_symbol(">> ");

        f.render_widget(Paragraph::new("mktui v0.1.0").style(self.theme.title), title_area);
        f.render_widget(Paragraph::new(String::from(&self.status_bar)).style(self.theme.muted_text), status_area);
        f.render_widget(
            Block::bordered()
            .title("Connect to")
            .border_style(top_area_style),
            top_area,
        );

        // Render Inputs
        f.render_widget(address_input, input_address_area);
        f.render_widget(username_input, input_username_area);
        f.render_widget(password_input, input_password_area);

        // Set the cursor position
        if self.input_mode {
            let input_position = match self.index_input {
                0 => input_address_area,
                1 => input_username_area,
                2 => input_password_area,
                _ => todo!(),
            };

            let input_scroll = match self.index_input {
                0 => address_scroll,
                1 => username_scroll,
                2 => password_scroll,
                _ => todo!(),
            };

            drop(ref_address_input);
            drop(ref_username_input);
            drop(ref_password_input);

            let ref_current_input = self.current_input.lock().unwrap();

            f.set_cursor_position(Position {
                x: (input_position.x + 1 + (ref_current_input.cursor() - input_scroll) as u16)
                    .min(input_position.x + input_position.width - 2),
                    y: input_position.y + 1,
            });
        }

        // Render message inputs
        f.render_widget(message_address_input, message_address_area);
        f.render_widget(message_username_input, message_username_area);
        f.render_widget(message_password_input, message_password_area);

        // Render the bottom table
        f.render_stateful_widget(table, bottom_area, &mut self.table_state);
    }

    pub fn render(&mut self, f: &mut Frame) {
        match self.state {
            AppState::Login => self.render_login(f),
            AppState::Main => self.render_dashboard(f),
            AppState::Detail => todo!(),
        }
        if self.theme_picker.is_some() {
            Self::render_theme_modal(f, self);
        }
    }

    /// Open the theme picker.
    ///
    /// This replaced cycling. With one built-in theme and 238 bundled base16 schemes,
    /// stepping through them one keypress at a time is not a way to find anything.
    pub fn open_theme_picker(&mut self) {
        let entries = crate::ui::theme::catalogue();
        let selected = entries
            .iter()
            .position(|e| e.id == self.theme.id)
            .unwrap_or(0);

        self.theme_picker = Some(ThemePicker {
            entries,
            query: String::new(),
            selected,
            offset: std::cell::Cell::new(0),
            original: self.theme.id.clone(),
        });
    }

    /// Apply whatever the picker is currently highlighting.
    ///
    /// Called on every movement so the choice is previewed against real data rather than
    /// a swatch — the point of a theme is how the tables look under it.
    pub fn preview_highlighted_theme(&mut self) {
        if let Some(id) = self.theme_picker.as_ref().and_then(|p| p.current()) {
            if id != self.theme.id {
                self.theme = crate::ui::theme::load(&id);
            }
        }
    }

    pub fn theme_picker_move(&mut self, delta: isize) {
        let Some(picker) = self.theme_picker.as_mut() else {
            return;
        };
        let len = picker.matches().len();
        if len == 0 {
            return;
        }
        let last = len - 1;
        picker.selected = match delta {
            d if d < 0 => picker.selected.saturating_sub(d.unsigned_abs()),
            d => (picker.selected + d as usize).min(last),
        };
        self.preview_highlighted_theme();
    }

    pub fn theme_picker_edit_query(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(picker) = self.theme_picker.as_mut() else {
            return;
        };
        edit(&mut picker.query);
        // The list just changed under the cursor.
        picker.selected = 0;
        picker.offset.set(0);
        self.preview_highlighted_theme();
    }

    /// Keep the highlighted theme and close.
    pub fn confirm_theme(&mut self) {
        if let Some(picker) = self.theme_picker.take() {
            // let chosen = self.theme.id.clone();
            self.status_bar = format!("Theme: {}", self.theme.name);
            let _ = picker;
            // // Remember it, so the choice survives a restart.
            // if let Err(e) = crate::config::save_theme(&chosen) {
            //     self.status_bar = format!("Theme: {} (not saved: {e})", self.theme.name);
            // }
        }
    }

    /// Close without keeping the preview.
    pub fn cancel_theme(&mut self) {
        if let Some(picker) = self.theme_picker.take() {
            self.theme = crate::ui::theme::load(&picker.original);
        }
    }

    /// The theme picker.
    ///
    /// A list rather than the cycle this replaced: 239 themes is not something to step
    /// through one keypress at a time. Typing filters, and every movement applies the
    /// highlighted theme to the screen behind the modal, so the choice is judged against real
    /// tables instead of a swatch.
    pub fn render_theme_modal(f: &mut Frame, app: &App) {
        let Some(picker) = app.theme_picker.as_ref() else {
            return;
        };
        let t = &app.theme;

        let area = Self::centered_rect(60, 70, f.area());
        f.render_widget(Clear, area);

        let matches = picker.matches();
        let selected = picker.selected.min(matches.len().saturating_sub(1));

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(t.border_focus)
            .title(Span::styled(
                    format!(" 🎨 Theme ({} of {}) ", matches.len(), picker.entries.len()),
                    t.title,
            ));
        let inner = block.inner(area);
        f.render_widget(block, area);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // search
                Constraint::Min(3),    // list
                Constraint::Length(1), // footer
            ])
            .split(inner);

        let search = if picker.query.is_empty() {
            Span::styled(" Type to search…", t.muted_text)
        } else {
            Span::styled(format!(" {}█", picker.query), t.warning)
        };
        f.render_widget(Paragraph::new(Line::from(search)), chunks[0]);

        let rows = chunks[1].height as usize;
        let offset = Self::visible_offset(picker.offset.get(), selected, rows, matches.len());
        picker.offset.set(offset);

        let items: Vec<ListItem> = matches
            .iter()
            .map(|entry| {
                let current = entry.id == t.id;
                let marker = if current { "● " } else { "  " };
                ListItem::new(Line::from(vec![
                        Span::styled(marker, t.success),
                        Span::styled(format!("{:<28}", entry.name), t.normal_text),
                        Span::styled(format!("{:<10}", entry.source.label()), t.muted_text),
                        Span::styled(entry.author.clone(), t.muted_text),
                ]))
            })
        .collect();

        let mut state = ListState::default()
            .with_offset(offset)
            .with_selected(Some(selected));

        f.render_stateful_widget(
            List::new(items).highlight_style(t.selected_row),
            chunks[1],
            &mut state,
        );

        if matches.len() > rows {
            let mut scrollbar_state = ScrollbarState::new(matches.len())
                .position(offset)
                .viewport_content_length(rows);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .style(t.border),
                area.inner(Margin {
                    vertical: 1,
                    horizontal: 0,
                }),
                &mut scrollbar_state,
            );
        }

        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                        " ↑↓ move · Enter keep · Esc cancel · Backspace edit ",
                        t.muted_text,
            ))),
            chunks[2],
        );
    }

    /// Smallest scroll that brings `selected` into view. Mirrors the tables' rule.
    fn visible_offset(current: usize, selected: usize, viewport: usize, total: usize) -> usize {
        if viewport == 0 {
            return 0;
        }
        let max_offset = total.saturating_sub(viewport);
        let mut offset = current.min(max_offset);
        if selected < offset {
            offset = selected;
        } else if selected >= offset + viewport {
            offset = selected + 1 - viewport;
        }
        offset.min(max_offset)
    }

    fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage((100 - percent_y) / 2),
                Constraint::Percentage(percent_y),
                Constraint::Percentage((100 - percent_y) / 2),
            ])
            .split(r);

        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage((100 - percent_x) / 2),
                Constraint::Percentage(percent_x),
                Constraint::Percentage((100 - percent_x) / 2),
            ])
            .split(vertical[1])[1]
    }

}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    let mut app = App::new();
    crossterm::execute!(stdout, crossterm::terminal::EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let mut device_rx = app.mndp_listener.start_discovery_stream();
    let sleep = time::sleep(Duration::from_millis(100));
    tokio::pin!(sleep);

    loop {
        terminal.draw(|f| app.render(f))?;
        let mut ui_tick = tokio::time::interval(Duration::from_millis(50));
        // let mut shared_channel = Arc::new(Mutex::new(app.client.clone().channel.lock().await));
        // let mut channel = shared_channel.lock().unwrap().take().unwrap();

        tokio::select! {
            Some(maybe_device) = device_rx.recv() => {
                match maybe_device {
                    Ok(device) => {
                        if !app.devices.contains(&device) {
                            app.devices.push(device);
                        }
                    },
                    Err(err) => {
                        match err {
                            MndpError::TimedOut => {
                                app.status_bar = String::from("listener timed out press 'r' ro refresh");
                                continue
                            }
                            _ => eprintln!("mndp listener error: {:?}", err),
                        }
                    }
                }
            }
            Some(msg) = async {
                let mut channel = app.client.channel.lock().await;
                if channel.is_some() {
                    channel.as_mut().unwrap().wait().await
                } else {
                    std::future::pending().await
                }
            } => {
                match msg {
                    russh::ChannelMsg::Data { ref data } => {
                        app.ssh_parser.process(data);
                    }
                    russh::ChannelMsg::ExtendedData { ref data, .. } => {
                        if let Ok(err_output) = std::str::from_utf8(data) {
                            app.ssh_log.push(err_output.to_string());
                        }
                    }
                    russh::ChannelMsg::Eof | russh::ChannelMsg::Close => {
                        app.ssh_log.push("[SSH session closed]".to_string());
                    }
                    _ => {}
                }
            }
            _ = ui_tick.tick() => {
                if app.handle_events().await? {
                    drop(device_rx);
                    break;
                }
            }
        }
    }

    // restore terminal
    crossterm::terminal::disable_raw_mode()?;
    crossterm::execute!(
        terminal.backend_mut(),
        crossterm::terminal::LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    Ok(())
}
