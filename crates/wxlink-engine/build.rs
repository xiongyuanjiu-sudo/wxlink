#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    if !cfg!(feature = "host") {
        return;
    }
    winres_helper::embed_targets(&[
        winres_helper::WinResTarget {
            bin_name: "wxlink-engine",
            original_filename: "wxlink-engine.exe",
            description: "wxlink 本地守护引擎服务",
            is_dll: false,
        },
        winres_helper::WinResTarget {
            bin_name: "wxlink-ctl",
            original_filename: "wxlink-ctl.exe",
            description: "wxlink 引擎控制命令行",
            is_dll: false,
        },
    ]);
}
