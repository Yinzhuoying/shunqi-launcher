#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // 单实例守卫：在创建任何窗口或 WebView2 之前拦截重复启动，避免多实例叠全屏截图层卡死鼠标
    if !shunqi_launcher_lib::single_instance_guard() {
        std::process::exit(0);
    }
    shunqi_launcher_lib::run();
}
