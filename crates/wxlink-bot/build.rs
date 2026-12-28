#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    if !cfg!(feature = "host") {
        return;
    }
    winres_helper::embed_targets(&[winres_helper::WinResTarget {
        bin_name: "wxlink-bot",
        original_filename: "wxlink-bot.exe",
        description: "wxlink 自动回复守护进程",
        is_dll: false,
    }]);
}
