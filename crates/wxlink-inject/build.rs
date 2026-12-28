#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    winres_helper::embed_targets(&[winres_helper::WinResTarget {
        bin_name: "inject",
        original_filename: "inject.exe",
        description: "wxlink 微信本地只读辅助进程启动器",
        is_dll: false,
    }]);
}
