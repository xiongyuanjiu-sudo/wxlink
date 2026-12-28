#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    winres_helper::embed_targets(&[winres_helper::WinResTarget {
        bin_name: "wxlink",
        original_filename: "wxlink.exe",
        description: "wxlink 微信本地只读工具命令行",
        is_dll: false,
    }]);
}
