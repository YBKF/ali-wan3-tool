//! 单个模型的参数配置页：参考图 + 生成参数。
//!
//! 每个模型持有自己的一个实例，切换模型就是换掉整页：
//! 参数、参考图列表、时长范围、图片/提示词上限都互不影响。
//!
//! 参数改动由本组件自己防抖落盘（`config.<model>.json`），
//! 主视图只在提交时读取一次快照。

use std::time::Duration;

use gpui_kit::component::{
    Disableable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, NumberInput},
    list::{List, ListState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, ExternalPaths, PathPromptOptions, Render,
    SharedString, Subscription, WeakEntity, Window, div, px,
};

use crate::app::WanApp;
use crate::config::{ModelConfig, ModelSpec, PRIME_NOTE, RATIOS, RESOLUTIONS, VERSIONS};
use crate::media::{self, RefImage};
use crate::ref_images::RefImagesDelegate;
use crate::task::{Debouncer, update_view, write_after_debounce};
use crate::ui::{self, Palette};

/// 参数修改后多久落盘（防抖，连续点击只写一次）
const CONFIG_SAVE_DELAY: Duration = Duration::from_millis(400);

pub struct ParamsPanel {
    spec: &'static ModelSpec,
    owner: WeakEntity<WanApp>,

    version_index: usize,
    resolution_index: usize,
    ratio_index: usize,
    duration: Entity<InputState>,
    smart_duration: bool,
    audio: bool,

    url_input: Entity<InputState>,
    images: Vec<RefImage>,
    /// 参考图列表（虚拟化 + 拖拽重排）；顺序即「图1」「图2」的引用顺序
    list_state: Entity<ListState<RefImagesDelegate>>,

    saver: Debouncer,
    status: Option<SharedString>,

    _duration_subscription: Subscription,
}

impl ParamsPanel {
    pub fn new(
        spec: &'static ModelSpec,
        config: ModelConfig,
        owner: WeakEntity<WanApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let smart_duration = config.duration < 0;
        let duration_default = if smart_duration {
            5
        } else {
            config.duration.clamp(spec.duration_min, spec.duration_max)
        };
        let duration = ui::number_input(
            window,
            cx,
            duration_default.to_string(),
            spec.duration_min as f64..=spec.duration_max as f64,
        );
        let url_input = ui::text_input(window, cx, "粘贴 https:// 图片地址", "");

        // 列表 delegate 回写本页，所以先拿到自己的弱引用
        let panel_handle = cx.weak_entity();
        let list_state =
            cx.new(|cx| ListState::new(RefImagesDelegate::new(panel_handle), window, cx));

        let duration_subscription =
            cx.subscribe(&duration, |this, _state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.mark_config_dirty(cx);
                }
            });

        Self {
            spec,
            owner,
            version_index: config.version_index(),
            resolution_index: RESOLUTIONS
                .iter()
                .position(|value| *value == config.resolution)
                .unwrap_or(2),
            ratio_index: RATIOS
                .iter()
                .position(|value| *value == config.ratio)
                .unwrap_or(0),
            duration,
            smart_duration,
            audio: config.audio,
            url_input,
            images: Vec::new(),
            list_state,
            saver: Debouncer::default(),
            status: None,
            _duration_subscription: duration_subscription,
        }
    }

    pub fn images(&self) -> &[RefImage] {
        &self.images
    }

    /// 提交时使用的参数快照。
    pub fn snapshot(&self, cx: &App) -> ModelConfig {
        ModelConfig {
            version: VERSIONS[self.version_index].1.to_string(),
            resolution: RESOLUTIONS[self.resolution_index].to_string(),
            ratio: RATIOS[self.ratio_index].to_string(),
            duration: if self.smart_duration {
                -1
            } else {
                self.duration_seconds(cx)
            },
            audio: self.audio,
        }
    }

    fn version(&self) -> &'static str {
        VERSIONS[self.version_index].1
    }

    /// 时长输入框的当前值，非法输入回落到 5 秒。
    fn duration_seconds(&self, cx: &App) -> i32 {
        self.duration
            .read(cx)
            .value()
            .to_string()
            .trim()
            .parse::<i32>()
            .unwrap_or(5)
            .clamp(self.spec.duration_min, self.spec.duration_max)
    }

    fn log(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        if let Some(owner) = self.owner.upgrade() {
            let _ = owner.update(cx, |app, cx| app.log(message, cx));
        }
    }

    fn warn(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = message.into();
        if let Some(owner) = self.owner.upgrade() {
            let _ = owner.update(cx, |app, cx| app.warn(message, cx));
        }
    }

    // ---------------------------------------------------------------- 持久化

    /// 参数一改就落盘；连续点击只写最后一次。
    fn mark_config_dirty(&mut self, cx: &mut Context<Self>) {
        let revision = self.saver.bump();
        let config = self.snapshot(cx);
        let spec = self.spec;

        self.status = Some(SharedString::from("待保存…"));
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = write_after_debounce(
                &this,
                cx,
                CONFIG_SAVE_DELAY,
                |panel| panel.saver.is_current(revision),
                move || config.save_for(spec),
            )
            .await;

            if let Some(result) = outcome {
                update_view(&this, cx, |panel, cx| {
                    panel.status = Some(match result {
                        Ok(()) => SharedString::from("已保存"),
                        Err(error) => {
                            panel.log(format!("参数保存失败：{error:#}"), cx);
                            SharedString::from(format!("保存失败：{error}"))
                        }
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ---------------------------------------------------------------- 参考图

    fn pick_local_images(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(SharedString::from("选择参考图")),
        });

        cx.spawn(async move |this, cx| match receiver.await {
            Ok(Ok(Some(paths))) => {
                this.update(cx, |this, cx| this.add_local_paths(paths, cx))
                    .ok();
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                this.update(cx, |this, cx| {
                    this.warn(format!("打开文件选择器失败：{error}"), cx)
                })
                .ok();
            }
            Err(_) => {}
        })
        .detach();
    }

    fn add_local_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        let mut files: Vec<std::path::PathBuf> =
            paths.into_iter().filter(|path| path.is_file()).collect();
        if files.is_empty() {
            return;
        }

        let room = self.image_room(cx);
        if room == 0 {
            return;
        }
        if files.len() > room {
            self.log(format!("最多再添加 {room} 张，已忽略多余的图片"), cx);
            files.truncate(room);
        }

        self.log(format!("正在处理 {} 张图片…", files.len()), cx);
        let decode = cx.background_executor().spawn(async move {
            files
                .into_iter()
                .map(|path| {
                    let prepared = media::prepare_local(&path);
                    (path, prepared)
                })
                .collect::<Vec<_>>()
        });

        cx.spawn(async move |this, cx| {
            let decoded = decode.await;
            this.update(cx, |this, cx| {
                for (path, result) in decoded {
                    match result {
                        Ok(image) => this.append_image(image, cx),
                        Err(error) => this.warn(format!("{}：{error:#}", path.display()), cx),
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn add_remote_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_room(cx) == 0 {
            return;
        }

        let url = self.url_input.read(cx).value().trim().to_string();
        match media::prepare_remote(&url) {
            Ok(image) => {
                self.append_image(image, cx);
                self.url_input.update(cx, |state, cx| {
                    state.set_value(SharedString::from(""), window, cx);
                });
                cx.notify();
            }
            Err(error) => self.warn(format!("{error:#}"), cx),
        }
    }

    /// 剩余可添加的参考图数量；已经满了会提示一次并返回 0。
    fn image_room(&mut self, cx: &mut Context<Self>) -> usize {
        let room = self.spec.max_images.saturating_sub(self.images.len());
        if room == 0 {
            let max = self.spec.max_images;
            self.warn(format!("参考图最多 {max} 张"), cx);
        }
        room
    }

    /// 追加一张参考图：记日志、刷新列表、重绘。
    ///
    /// 改 `self.images` 的唯一入口，保证列表与页面不会走散。
    fn append_image(&mut self, image: RefImage, cx: &mut Context<Self>) {
        self.log(
            format!("已添加参考图 {}（{}）", image.label, image.info),
            cx,
        );
        self.images.push(image);
        self.sync_image_list(cx);
        cx.notify();
    }

    /// 把 `self.images` 整份灌进参考图列表。
    ///
    /// 只能在事件回调里调用：列表的重排/删除是自己改完 delegate 再写回本页的，
    /// 若在渲染期反过来读会和它自己的 `Render` 借冲突。
    fn sync_image_list(&mut self, cx: &mut Context<Self>) {
        let items = self.images.clone();
        self.list_state.update(cx, |state, cx| {
            state.delegate_mut().reset(items);
            cx.notify();
        });
    }

    /// 参考图列表增删/重排后的回写入口。
    pub(crate) fn apply_images(&mut self, images: Vec<RefImage>, cx: &mut Context<Self>) {
        self.images = images;
        cx.notify();
    }

    // ---------------------------------------------------------------- 渲染

    fn render_params(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let version_options: Vec<(&'static str, &'static str)> = VERSIONS.to_vec();
        let resolution_options: Vec<(&'static str, &'static str)> =
            RESOLUTIONS.iter().map(|value| (*value, *value)).collect();
        let ratio_options: Vec<(&'static str, &'static str)> =
            RATIOS.iter().map(|value| (*value, *value)).collect();

        let status = self
            .status
            .clone()
            .unwrap_or_else(|| SharedString::from("已保存"));

        let body = v_flex()
            .gap_4()
            .w_full()
            .child(ui::field_row(
                p,
                "模型版本 model",
                v_flex()
                    .gap_2()
                    .w_full()
                    .child(ui::segmented(
                        "model-version",
                        &version_options,
                        self.version(),
                        cx,
                        |this: &mut ParamsPanel, value, cx| {
                            if let Some(index) = VERSIONS.iter().position(|(_, v)| *v == value) {
                                this.version_index = index;
                                this.mark_config_dirty(cx);
                            }
                        },
                    ))
                    .child(ui::hint(p, PRIME_NOTE))
                    .into_any_element(),
            ))
            .child(ui::field_row(
                p,
                "清晰度 resolution",
                ui::segmented(
                    "resolution",
                    &resolution_options,
                    RESOLUTIONS[self.resolution_index],
                    cx,
                    |this: &mut ParamsPanel, value, cx| {
                        if let Some(index) = RESOLUTIONS.iter().position(|v| *v == value) {
                            this.resolution_index = index;
                            this.mark_config_dirty(cx);
                        }
                    },
                ),
            ))
            .child(ui::field_row(
                p,
                "比例 ratio",
                ui::segmented(
                    "ratio",
                    &ratio_options,
                    RATIOS[self.ratio_index],
                    cx,
                    |this: &mut ParamsPanel, value, cx| {
                        if let Some(index) = RATIOS.iter().position(|v| *v == value) {
                            this.ratio_index = index;
                            this.mark_config_dirty(cx);
                        }
                    },
                ),
            ))
            .child(
                h_flex()
                    .gap_6()
                    .items_start()
                    .w_full()
                    .child(ui::field_row(
                        p,
                        &format!(
                            "时长 duration（{}~{} 秒）",
                            self.spec.duration_min, self.spec.duration_max
                        ),
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                NumberInput::new(&self.duration)
                                    .w(px(120.))
                                    .disabled(self.smart_duration),
                            )
                            .child(
                                Switch::new("smart-duration")
                                    .label("智能时长")
                                    .checked(self.smart_duration)
                                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                        this.smart_duration = *checked;
                                        this.mark_config_dirty(cx);
                                    })),
                            )
                            .into_any_element(),
                    ))
                    .child(ui::field_row(
                        p,
                        "声音 audio",
                        Switch::new("audio-switch")
                            .label("输出视频包含声音")
                            .checked(self.audio)
                            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                                this.audio = *checked;
                                this.mark_config_dirty(cx);
                            }))
                            .into_any_element(),
                    )),
            )
            .child(ui::hint(
                p,
                format!(
                    "修改后自动保存到 {} · {status}",
                    ModelConfig::file_path(self.spec).display()
                ),
            ))
            .into_any_element();

        ui::section(p, Some("生成参数 parameters"), None, body)
    }

    fn render_images(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let count = self.images.len();
        let max = self.spec.max_images;

        // 列表为空时换成一行提示，避免 0 高度的虚拟列表
        let list: AnyElement = if count == 0 {
            ui::hint(
                p,
                "还没有参考图：点击「选择本地图片」，或把图片直接拖进这个区域，也可以粘贴公网的图片地址。",
            )
        } else {
            // 列表滚到边界后，滚轮不再带动外面整页
            ui::scroll_contained(List::new(&self.list_state).max_h(px(ui::IMAGE_LIST_MAX_HEIGHT)))
        };

        let controls = h_flex()
            .gap_2()
            .w_full()
            .child(
                Button::new("pick-images")
                    .label("选择本地图片")
                    .primary()
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.pick_local_images(cx)),
                    ),
            )
            .child(Input::new(&self.url_input).flex_1())
            .child(
                Button::new("add-remote-image")
                    .label("添加链接")
                    .outline()
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.add_remote_image(window, cx)
                    })),
            )
            .child(
                Button::new("clear-images")
                    .label("清空")
                    .outline()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.images.clear();
                        this.sync_image_list(cx);
                        cx.notify();
                    })),
            );

        let mut tip = format!(
            "已选 {count}/{max} 张 · 按住某一行拖动可调整顺序 · 本地图片自动转 Base64 上传（单张 ≤ 20MB，超限会自动压缩）"
        );
        if max > 10 {
            tip.push_str("；图片较多或较大时建议改用公网链接上传");
        }

        let body = v_flex()
            .gap_3()
            .w_full()
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted_fg)
                    .child(SharedString::from(tip)),
            )
            .child(controls)
            .child(list)
            .can_drop(|drag: &dyn std::any::Any, _, _| drag.is::<ExternalPaths>())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_local_paths(paths.paths().to_vec(), cx);
            }))
            .into_any_element();

        ui::section(p, Some("参考图 reference_image"), None, body)
    }
}

impl Render for ParamsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::new(cx);

        v_flex()
            .gap_4()
            .w_full()
            .child(self.render_params(&p, cx))
            .child(self.render_images(&p, cx))
    }
}
