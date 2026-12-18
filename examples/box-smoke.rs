//! A smoke test for the Box backend: a list whose selection moves every
//! two seconds, printing the actions Box sends.
use molerat::Molerat;
use std::time::Duration;

#[derive(Debug)]
enum Message {
    Select(usize),
    Run(usize),
}

fn main() {
    let items = ["cargo build --release", "git status", "ls -la"];
    let mut molerat = Molerat::<Message>::new_box("Smoke");
    println!("connected: {}", molerat.is_box_connected());
    let mut selected = 0;
    loop {
        molerat.publish(|ui| {
            ui.text_input("query", "Search history", "cargo");
            ui.status("count", format!("{} results", items.len()));
            ui.list_box("results", "Results", |ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.list_box_option(i.to_string(), *item)
                        .selected(i == selected)
                        .focused(i == selected)
                        .on_focus(move || Message::Select(i))
                        .on_click(move || Message::Run(i));
                }
            });
        });
        std::thread::sleep(Duration::from_secs(2));
        for m in molerat.messages() {
            println!("{m:?}");
            if let Message::Select(i) = m { selected = i; }
        }
        selected = (selected + 1) % items.len();
    }
}
