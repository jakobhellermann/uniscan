#![windows_subsystem = "windows"]
mod utils;
mod widgets;
mod workers;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use masonry::properties::BarColor;
use masonry::properties::types::Length;
use masonry::theme::default_property_set;
use rabex::typetree::NullTypeTreeProvider;
use rabex_env::Environment;
use rabex_env::resolver::GameFiles;
use uniscan::{ScanResults, ScriptFilter, UniScan};
use winit::error::EventLoopError;
use xilem::core::one_of::OneOf2;
use xilem::core::{NoElement, ViewSequence, fork};
use xilem::style::{Background, BorderColor, BorderWidth, CornerRadius, Padding, Style};
use xilem::tokio::sync::mpsc::UnboundedSender;
use xilem::view::{
    CrossAxisAlignment, FlexExt, MainAxisAlignment, flex_col, flex_row, label, portal, prose,
    sized_box, text_button, text_input, virtual_scroll, worker, worker_raw,
};
use xilem::{Color, EventLoop, ViewCtx, WidgetView, WindowOptions, Xilem};

use widgets::margin;
use widgets::number_input::{NumberInputState, number_input};

use crate::widgets::progress_bar_integer::{Progress, progress_bar};
use crate::workers::{generic, rescan};

pub const COLOR_ERROR: Color = Color::from_rgb8(255, 51, 51);
pub const BACKGROUND_COLOR: Color = Color::from_rgb8(18, 18, 20);
pub const HIGHLIGHT_COLOR: Color = Color::from_rgb8(36, 36, 40);
pub const BUTTON_COLOR: Color = Color::from_rgb8(60, 90, 140);
pub const BUTTON_DISABLED_COLOR: Color = Color::from_rgb8(55, 55, 60);

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

enum View {
    GameSelect,
    Main,
}

struct UnityGame {
    name: String,
    path: PathBuf,
}
struct SteamGame {
    game: UnityGame,
    app_id: u32,
}

struct GameSelect {
    steam_games: Vec<SteamGame>,
    custom_selection: Option<UnityGame>,

    game_selection: SelectedGame,
}

struct Main {
    query_raw: String,
    script_filter_raw: String,
    script_filter: ScriptFilter,
    limit: NumberInputState<usize>,
    results: Option<ScanResults>,
}

struct App {
    view: View,

    gameselect: GameSelect,
    main: Main,

    // Shared
    error: Result<()>,
    progress: Progress,
    sender_rescan: Option<UnboundedSender<rescan::Request>>,
    sender_generic: Option<UnboundedSender<generic::Request>>,
    uniscan: Arc<Mutex<Option<UniScan>>>,
    uniscan_cancel: Arc<AtomicBool>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            view: View::GameSelect,

            gameselect: GameSelect {
                steam_games: Vec::new(),
                custom_selection: None,
                game_selection: SelectedGame::None,
            },
            main: Main {
                query_raw: "".into(),
                script_filter: ScriptFilter::new(""),
                script_filter_raw: String::new(),
                limit: NumberInputState::new(500),
                results: None,
            },

            error: Result::Ok(()),
            progress: Progress::Done,
            sender_rescan: None,
            sender_generic: None,
            uniscan: Default::default(),
            uniscan_cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

enum SelectedGame {
    None,
    Steam(usize),
    Custom,
}

// Shared
impl App {
    fn go_to_main(&mut self, selection: SelectedGame) {
        self.gameselect.game_selection = selection;

        self.view = View::Main;
        self.clear_error();
        self.send_command(generic::Request::LoadGame(
            self.selected_game().path.clone(),
        ));
    }
    fn go_to_gameselect(&mut self) {
        self.cancel_scan();

        self.view = View::GameSelect;

        self.main.results = None;
        self.set_script_filter(String::new());
        self.set_query(String::new());
        self.clear_error();

        self.gameselect.game_selection = SelectedGame::None;

        self.uniscan.clear_poison();
        *self.uniscan.lock().unwrap() = None;
        // TODO: cancel tasks?
    }

    fn clear_error(&mut self) {
        self.error = Ok(());
    }
    fn set_error(&mut self, err: anyhow::Error) {
        self.progress = Progress::Done;
        self.error = Err(err);
    }
    fn set_error_with<T>(&mut self, f: impl Fn(&mut App) -> Result<T>) {
        let result = f(self);
        self.error = result.map(drop);
    }
    fn send_rescan_command(&self, cmd: rescan::Request) {
        let _ = self.sender_rescan.as_ref().unwrap().send(cmd);
    }
    fn send_command(&self, cmd: generic::Request) {
        let _ = self.sender_generic.as_ref().unwrap().send(cmd);
    }
}

// View: GameSelect
impl App {
    pub fn selected_game(&self) -> &UnityGame {
        match self.gameselect.game_selection {
            SelectedGame::None => unreachable!(),
            SelectedGame::Steam(i) => &self.gameselect.steam_games[i].game,
            SelectedGame::Custom => self.gameselect.custom_selection.as_ref().unwrap(),
        }
    }
    pub fn gameselect_open_custom(&mut self) {
        self.send_command(generic::Request::OpenGame);
    }
}

// View: Main
impl App {
    fn set_query(&mut self, query: String) {
        self.main.query_raw = query;
        self.reload();
    }
    fn set_script_filter(&mut self, script_filter: String) {
        self.main.script_filter_raw = script_filter;
        let new_filter = ScriptFilter::new(&self.main.script_filter_raw);
        if new_filter != self.main.script_filter {
            self.main.script_filter = new_filter;
            self.reload();
        }
    }

    fn cancel_scan(&self) {
        self.uniscan_cancel.store(true, Ordering::Release);
    }

    fn reload(&self) {
        self.cancel_scan();
        utils::time("send rescan", || {
            let query = match self.main.query_raw.as_str() {
                "" => ".".into(),
                other => other.to_owned(),
            };

            self.send_rescan_command(rescan::Request::Scan {
                query,
                script: self.main.script_filter.clone(),
                limit: self.main.limit.last_valid,
            });
        });
    }

    fn results(&self) -> &[uniscan::jaq_json::Val] {
        match self.main.results {
            Some(ref scan) => scan.items.as_slice(),
            None => &[],
        }
    }

    fn export(&mut self) -> Result<()> {
        let results = self.results();

        let formatted = uniscan::to_pretty_json_array(results);
        let game = &self.selected_game().name;
        let dir = std::env::temp_dir().join("uniscan").join(game);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("out.json");
        std::fs::write(&path, &formatted)?;
        opener::open(&path)?;

        Ok(())
    }

    fn save(&mut self) -> Result<()> {
        let results = self.results();
        let formatted = uniscan::to_pretty_json_array(results);
        self.send_command(generic::Request::Save(formatted));

        Ok(())
    }
}

// UI
impl App {
    fn ui(&mut self) -> impl WidgetView<App> + use<> {
        let content = match self.view {
            View::GameSelect => OneOf2::A(self.ui_gameselect()),
            View::Main => OneOf2::B(self.ui_main()),
        };
        let content = flex_col(content)
            .padding(8.)
            .background_color(BACKGROUND_COLOR);
        fork(content, App::workers(Arc::clone(&self.uniscan)))
    }

    fn ui_gameselect(&mut self) -> impl WidgetView<App> + use<> {
        let header = label("Select a unity game").text_size(26.);

        flex_col((
            flex_row(header),
            self.error_ui(),
            portal({
                let items = self
                    .gameselect
                    .steam_games
                    .iter()
                    .enumerate()
                    .map(|(i, game)| {
                        flex_row((
                            sized_box(
                                text_button("Open", move |state: &mut App| {
                                    state.go_to_main(SelectedGame::Steam(i))
                                })
                                .padding(4.),
                            ),
                            sized_box(label(game.app_id.to_string())).width(Length::px(60.)),
                            label(game.game.name.as_str()),
                        ))
                    })
                    .collect::<Vec<_>>();
                let items_empty = items.is_empty();
                sized_box(
                    flex_col((
                        items,
                        items_empty.then(|| label("No steam games detected.")),
                        self.gameselect.custom_selection.as_ref().map(|game| {
                            flex_row((
                                sized_box(
                                    text_button("Open", move |state: &mut App| {
                                        state.go_to_main(SelectedGame::Custom)
                                    })
                                    .padding(4.),
                                ),
                                label(game.name.as_str()),
                            ))
                        }),
                        text_button("Open another", App::gameselect_open_custom).padding(4.),
                    ))
                    .cross_axis_alignment(CrossAxisAlignment::Start),
                )
                .expand()
            })
            .flex(1.),
        ))
        .cross_axis_alignment(CrossAxisAlignment::Fill)
    }

    fn ui_main(&mut self) -> impl WidgetView<App> + use<> {
        let search = flex_row((
            text_input(self.main.query_raw.clone(), App::set_query)
                .placeholder(".m_GameObject | deref | .m_Name")
                .flex(1.),
            sized_box(text_input(
                self.main.script_filter_raw.clone(),
                App::set_script_filter,
            ))
            .width(Length::px(180.)),
        ));
        let content = virtual_scroll(
            0..self.results().len() as i64 + 1,
            |state: &mut App, index| {
                let index = index as usize;
                let results = state.results();

                if index == results.len() {
                    let missing = match state.main.results {
                        Some(ref scan) => scan.count.saturating_sub(state.main.limit.last_valid),
                        None => 0,
                    };
                    return label(match missing {
                        0 => String::new(),
                        n => format!("... ({n} more)"),
                    })
                    .boxed();
                }

                let Some(value) = results.get(index) else {
                    return flex_col(()).boxed();
                };

                let val = uniscan::to_pretty_json(value);

                margin(
                    sized_box(prose(val))
                        .background_color(HIGHLIGHT_COLOR)
                        .padding(4.),
                    Padding::bottom(8.),
                )
                .boxed()
            },
        );

        let can_export = self
            .main
            .results
            .as_ref()
            .is_some_and(|scan| scan.count != 0);

        flex_col((
            search,
            self.error_ui(),
            self.main.results.as_ref().map(|scan| {
                let text = format!("Found {} results ({})", scan.count, scan.query_count);
                label(text)
            }),
            sized_box(content).expand_height().flex(1.0),
            flex_row((
                sized_box(text_button("Back", App::go_to_gameselect)),
                flex_row((self
                    .progress
                    .unfinished()
                    .map(|progress| progress_bar(progress).flex(1.)),))
                .flex(1.),
                flex_row((
                    label("Limit:"),
                    sized_box(number_input(
                        self.main.limit.clone(),
                        |state: &mut App, limit| {
                            let changed = limit.last_valid != state.main.limit.last_valid;
                            state.main.limit = limit;
                            if changed {
                                state.reload();
                            }
                        },
                    ))
                    .width(Length::px(60.)),
                    text_button("Open as JSON", |app: &mut App| app.error = app.export())
                        .disabled(!can_export)
                        .background_color(BUTTON_COLOR)
                        .disabled_background(Background::Color(BUTTON_DISABLED_COLOR)),
                    text_button("Save to file", |app: &mut App| app.error = app.save())
                        .disabled(!can_export)
                        .background_color(BUTTON_COLOR)
                        .disabled_background(Background::Color(BUTTON_DISABLED_COLOR)),
                )),
            ))
            .main_axis_alignment(MainAxisAlignment::SpaceBetween),
        ))
        .cross_axis_alignment(CrossAxisAlignment::Fill)
    }

    fn error_ui(&mut self) -> impl WidgetView<App> + use<> {
        self.error
            .as_ref()
            .err()
            .map(|e| {
                prose(format!("{:?}", e))
                    .line_break_mode(masonry::properties::LineBreaking::WordWrap)
                    .text_color(COLOR_ERROR)
                    .boxed()
            })
            .unwrap_or_else(|| label("").boxed())
    }

    fn workers(
        uniscan: Arc<Mutex<Option<UniScan>>>,
    ) -> impl ViewSequence<App, (), ViewCtx, NoElement> {
        // let x = Arc::clone(&self.uniscan);
        (
            worker(
                workers::generic::worker,
                |state: &mut App, sender| {
                    state.sender_generic = Some(sender);
                    auto_select(state);
                },
                |state: &mut App, res: Result<generic::Response>| match res {
                    Ok(res) => match res {
                        generic::Response::Noop => {}
                        generic::Response::OpenAnotherGame(path) => {
                            let Some(path) = path else {
                                return;
                            };
                            state.set_error_with(|app| {
                                app.gameselect.custom_selection =
                                    Some(unity_game_from_path(&path)?);
                                Ok(())
                            });
                        }
                        generic::Response::Stats(stats) => {
                            if state.main.script_filter_raw.is_empty() {
                                state.set_script_filter(stats.most_used_script);
                            }
                        }
                        generic::Response::Loaded(uniscan) => {
                            state.uniscan_cancel = Arc::clone(&uniscan.cancel);
                            *state.uniscan.lock().unwrap() = Some(uniscan);
                        }
                        generic::Response::Progress(progress) => state.progress = progress,
                    },
                    Err(err) => state.set_error(err),
                },
            ),
            worker_raw(
                move |a, b| workers::rescan::worker(uniscan.clone(), a, b),
                |state: &mut App, sender| state.sender_rescan = Some(sender),
                |state, res: Result<rescan::Response>| match res {
                    Ok(res) => match res {
                        rescan::Response::ScanFinished(scan) => {
                            state.clear_error();
                            state.main.results = Some(scan);
                        }
                        rescan::Response::Error(err) => state.set_error(err),
                        rescan::Response::ProgressUpdate(progress) => {
                            state.progress = progress;
                        }
                    },
                    Err(err) => state.set_error(err),
                },
            ),
        )
    }
}

const AUTOSELECT_GAME: Option<&'static str> = None;
fn auto_select(state: &mut App) {
    let Some(game) = AUTOSELECT_GAME else {
        return;
    };
    let index = state
        .gameselect
        .steam_games
        .iter()
        .position(|x| x.game.name.to_lowercase().contains(game))
        .unwrap();
    state.go_to_main(SelectedGame::Steam(index));
}

fn main() -> Result<(), EventLoopError> {
    {
        use tracing_subscriber::EnvFilter;
        use tracing_subscriber::fmt::format::FmtSpan;
        // Span durations via `close` events. The masonry/winit/gpu render stack is muted by
        // default so scan/typetree timings aren't drowned out; override with `RUST_LOG`, e.g.
        // `RUST_LOG=info,rabex_env=trace,unity_typetree_gen=trace,dotnetdll=trace`.
        const DEFAULT: &str = "info,\
            masonry=warn,masonry_core=warn,masonry_winit=warn,\
            winit=warn,vello=warn,wgpu=warn,wgpu_core=warn,wgpu_hal=warn,naga=warn,\
            cosmic_text=warn,skrifa=warn,swash=warn";
        tracing_subscriber::fmt()
            .with_target(true)
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT)),
            )
            .with_span_events(FmtSpan::CLOSE)
            .with_writer(std::io::stderr)
            .init();
    }

    let mut app = App::default();

    app.set_error_with(|app| Ok(app.gameselect.steam_games = find_games()?));

    let mut properties = default_property_set();

    properties.insert::<widgets::progress_bar_integer::widget::ProgressBar, _>(CornerRadius {
        radius: 5.,
    });
    properties.insert::<widgets::progress_bar_integer::widget::ProgressBar, _>(BorderWidth {
        width: masonry::theme::BORDER_WIDTH,
    });
    properties.insert::<widgets::progress_bar_integer::widget::ProgressBar, _>(Background::Color(
        masonry::theme::ZYNC_900,
    ));
    properties.insert::<widgets::progress_bar_integer::widget::ProgressBar, _>(BorderColor {
        color: masonry::theme::ZYNC_800,
    });
    properties.insert::<widgets::progress_bar_integer::widget::ProgressBar, _>(BarColor(
        masonry::theme::ACCENT_COLOR,
    ));

    let app = Xilem::new_simple(app, App::ui, WindowOptions::new("uniscan"))
        .with_default_properties(properties);
    app.run_in(EventLoop::with_user_event())?;
    Ok(())
}

fn find_games() -> Result<Vec<SteamGame>> {
    let steam_dir = steamlocate::SteamDir::locate()?;

    let mut results = Vec::new();
    for lib in steam_dir.libraries()? {
        let lib = lib?;
        for app in lib.apps() {
            let app = app?;

            let Ok(path) = GameFiles::probe_dir(&lib.resolve_app_dir(&app)) else {
                continue;
            };

            let game = UnityGame {
                name: app.name.clone().unwrap_or_else(|| app.install_dir.clone()),
                path,
            };
            results.push(SteamGame {
                game,
                app_id: app.app_id,
            })
        }
    }

    Ok(results)
}

fn unity_game_from_path(path: &Path) -> Result<UnityGame> {
    let env = Environment::new_in(path, NullTypeTreeProvider)?;
    let name = env.app_info()?.name;

    Ok(UnityGame {
        name,
        path: env.game_files.game_dir,
    })
}
