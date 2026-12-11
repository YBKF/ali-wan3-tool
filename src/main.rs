//! 阿里万相 3.0（wan3.0）视频生成工具。
//!
//! 全能参考模式：上传参考图 + 提示词，可设置清晰度 / 比例 / 时长 / 是否启用声音，
//! 生成完成后自动把视频下载到本地输出目录。
//!
//! # 模块划分
//!
//! | 模块 | 职责 |
//! | ---- | ---- |
//! | [`api`] | 百炼接口：请求体、创建任务、查询任务、下载视频 |
//! | [`app`] | 主视图：界面状态与渲染 |
//! | [`config`] | 本地配置（`config.app.json`、`config.<model>.json` 与 `prompt.txt`） |
//! | [`media`] | 参考图校验、压缩与 Base64 编码 |
//! | [`params_panel`] | 单个模型的参数配置页：参考图 + 生成参数 |
//! | [`ref_images`] | 参考图列表：虚拟化 `List` 与拖拽重排 |
//! | [`settings`] | 连接设置弹窗 |
//! | [`single_instance`] | 单实例：重复启动时唤醒已运行的窗口 |
//! | [`task`] | 生成任务的阶段状态机与异步管线 |
//! | [`templates`] | 提示词模版（`video_gen_prompt` 目录下的 `*.prompt.txt`） |
//! | [`templates_ui`] | 提示词模版管理弹窗与新建模版弹窗 |
//! | [`ui`] | 展示层公共件：主题取色、卡片、表单行、分段选择器 |
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod app;
mod config;
mod constants;
mod media;
mod params_panel;
mod ref_images;
mod settings;
mod single_instance;
mod task;
mod templates;
mod templates_ui;
mod types;
mod ui;

use gpui_kit::prelude::*;
use gpui_kit::{SharedString, TitlebarOptions, WindowBounds, WindowOptions, px, size};

use crate::config::Config;
use crate::single_instance::SingleInstance;

fn main() {
    // 单实例模式默认关闭，只有配置里显式开启才生效；改动需重启。
    // 已有实例在跑时先唤醒它，然后安静退出。
    let single_instance = if Config::load().single_instance {
        match SingleInstance::claim() {
            Some(handle) => Some(handle),
            None => return,
        }
    } else {
        None
    };

    tracing_subscriber::fmt::init();

    gpui_kit::application()
        // 完整图标库：模版列表要用到默认包里没有的铅笔 / 垃圾桶图标
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(880.)), cx)),
                window_min_size: Some(size(px(960.), px(640.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("阿里云视频生成工具")),
                    appears_transparent: false,
                    ..Default::default()
                }),
                ..Default::default()
            };

            // 从 gpui-kit v0.13 起打开窗口是异步的：任务完成后才拿到窗口句柄，
            // 因此单实例的唤醒轮询也放到同一个任务里注册。
            // 任务被丢弃会取消开窗，所以必须 detach。
            cx.spawn(async move |cx| {
                let (window, _) = cx
                    .update(|cx| {
                        gpui_kit::open_window(options, cx, |window, cx| {
                            cx.new(|cx| app::WanApp::new(window, cx))
                        })
                    })
                    .await?;

                if let Some(single_instance) = &single_instance {
                    cx.update(|cx| single_instance.watch(window, cx));
                }

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        });
}
