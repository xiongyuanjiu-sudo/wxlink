#[path = "../winres_helper.rs"]
mod winres_helper;

fn main() {
    winres_helper::embed_targets(&[winres_helper::WinResTarget {
        bin_name: "wxlink-mcp",
        original_filename: "wxlink-mcp.exe",
        description: "wxlink MCP 协议服务端",
        is_dll: false,
    }]);
}
