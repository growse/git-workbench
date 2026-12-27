mod app;
mod auth;
mod checkout;
mod forge;
mod github;
mod gitlab;
mod markdown;
#[cfg(test)]
mod mock;
mod theme;
mod ui;

use anyhow::{Result, bail};
use app::App;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use std::time::Duration;

fn parse_args() -> Result<Option<String>> {
    let mut args = std::env::args().skip(1);
    let mut repo = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-R" | "--repo" => repo = args.next(),
            "-h" | "--help" => {
                println!(
                    "git-workbench [-R [host/]owner/repo]\n\nBrowse GitHub PRs or GitLab MRs, and issues, for the current repo."
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok(repo)
}

fn main() -> Result<()> {
    let repo = match parse_args()? {
        Some(r) => forge::parse_repo_arg(&r)?,
        None => forge::detect_repo()?,
    };

    let forge = forge::connect(&repo)?;
    let mut app = App::new(repo, forge);
    let mut terminal = ratatui::init();
    // Capture the mouse so wheel events reach us as scroll events. Without
    // this, terminals translate the wheel into arrow keys (and trackpad
    // sideways jitter into ←/→, which switches tabs).
    execute!(std::io::stdout(), EnableMouseCapture)?;
    // ratatui's panic hook restores the screen but not mouse mode.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        hook(info);
    }));
    let res = run(&mut terminal, &mut app);
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    res?;

    if let Some(pr) = &app.checkout {
        let kind = app.repo.kind;
        println!(
            "Checking out {} {}{}…",
            kind.short(),
            kind.sigil(),
            pr.number
        );
        checkout::checkout(&app.repo, pr)?;
    }
    Ok(())
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    while !app.quit {
        while let Ok(msg) = app.rx.try_recv() {
            app.handle_msg(msg);
        }
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                Event::Mouse(m) => app.on_mouse(m),
                _ => {}
            }
        } else {
            app.tick = app.tick.wrapping_add(1);
            app.on_tick();
        }
    }
    Ok(())
}
