mod app;
mod github;
mod markdown;
mod theme;
mod ui;

use anyhow::{Result, bail};
use app::App;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::process::{Command, ExitCode};
use std::time::Duration;

fn parse_args() -> Result<Option<String>> {
    let mut args = std::env::args().skip(1);
    let mut repo = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "-R" | "--repo" => repo = args.next(),
            "-h" | "--help" => {
                println!(
                    "git-workbench [-R owner/repo]\n\nBrowse GitHub PRs and issues for the current repo."
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok(repo)
}

fn main() -> Result<ExitCode> {
    let repo = match parse_args()? {
        Some(r) => r,
        None => github::detect_repo()?,
    };

    let mut app = App::new(repo);
    let mut terminal = ratatui::init();
    let res = run(&mut terminal, &mut app);
    ratatui::restore();
    res?;

    if let Some(n) = app.checkout {
        println!("Checking out PR #{n}…");
        let status = Command::new("gh")
            .args(["pr", "checkout", &n.to_string(), "-R", &app.repo])
            .status()?;
        return Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    Ok(ExitCode::SUCCESS)
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    while !app.quit {
        while let Ok(msg) = app.rx.try_recv() {
            app.handle_msg(msg);
        }
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(80))? {
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                app.on_key(key);
            }
        } else {
            app.tick = app.tick.wrapping_add(1);
        }
    }
    Ok(())
}
