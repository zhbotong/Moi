// rust-embed 要求目录存在。前端还没构建（Moi/dist 为空）时放一个占位页，让后端照样能编译。
fn main() {
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dist");
    let _ = std::fs::create_dir_all(&dist);
    let index = dist.join("index.html");
    if !index.exists() {
        let _ = std::fs::write(
            &index,
            "<!doctype html><meta charset=utf-8><title>Moi</title><p>前端尚未构建：在项目根目录运行 <code>pnpm build</code>，或用 <code>pnpm dev</code> 开发。</p>",
        );
    }
    println!("cargo:rerun-if-changed=build.rs");
}
