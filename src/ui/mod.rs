mod appearance;
mod client;
mod engine;
mod window;

use gpui_kit::*;

/// 运行由窗口启动的共享后台进程。
pub(crate) fn run_worker(path: Option<&str>) {
    if let Err(error) = engine::run_worker(path) {
        eprintln!("{}", error.to_json());
        std::process::exit(error.exit_code());
    }
}

/// 打开搜索窗口，按需连接或启动共享索引服务。
pub(crate) fn run(args: &[String]) {
    unsafe extern "system" {
        fn FreeConsole() -> i32;
    }
    // 命令行动作保留控制台。仅在打开窗口时释放双击启动所分配的控制台。
    unsafe { FreeConsole() };
    #[cfg(debug_assertions)]
    let fixture = match args.first().map(String::as_str) {
        Some("--visual-fixture-light") => Some(WindowAppearance::Light),
        Some("--visual-fixture-dark") => Some(WindowAppearance::Dark),
        _ => None,
    };
    #[cfg(not(debug_assertions))]
    let fixture: Option<WindowAppearance> = None;
    let client = if fixture.is_some() {
        Err(client::Failure::new("VISUAL_FIXTURE", ""))
    } else {
        client::Client::from_args(args)
    };
    application().with_assets(assets::Assets).run(move |cx| {
        init(cx);
        component::set_locale("zh-CN");
        appearance::sync(None, cx);
        window::bind_keys(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1060.), px(640.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(700.), px(380.))),
            titlebar: Some(TitlebarOptions {
                title: Some("diskseek".into()),
                ..component::TitleBar::title_bar_options()
            }),
            ..component::TitleBar::window_options()
        };
        match open_window(options, cx, |window, cx| {
            appearance::sync(Some(window), cx);
            window
                .observe_window_appearance(move |window, cx| {
                    if let Some(mode) = fixture {
                        appearance::apply(mode, cx);
                    } else {
                        appearance::sync(Some(window), cx);
                    }
                })
                .detach();
            let view = cx.new(|cx| window::SearchWindow::new(client, window, cx));
            #[cfg(debug_assertions)]
            if let Some(mode) = fixture {
                window.set_window_title("diskseek visual review");
                appearance::apply(mode, cx);
                view.update(cx, |this, cx| this.set_visual_fixture(window, cx));
            }
            view
        }) {
            Ok(_) => cx.activate(true),
            Err(e) => eprintln!("无法打开 diskseek 窗口：{e}"),
        }
    });
}
