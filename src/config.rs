//! 本地配置持久化。
//!
//! 三类文件，各管一件事：
//! - `config.app.json`：连接类设置（API Key / 业务空间 / 地域 / 输出目录 / 单实例 / 上次选中的模型）
//! - `config.<model>.json`：每个模型自己的生成参数，互不影响
//! - `prompt.txt`：提示词，所有模型共用
//!
//! 旧版把所有字段混在 `config.json` 里；启动读取时会自动迁移：
//! 模型参数拆到各自的模型文件，连接设置写入 `config.app.json`，
//! 然后把 `config.json` 改名为 `config.json.bak`。

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 地域列表：(显示名, region 标识)。model / endpoint / API Key 必须同地域。
pub const REGIONS: &[(&str, &str)] = &[
    ("北京", "cn-beijing"),
    ("新加坡", "ap-southeast-1"),
    ("东京", "ap-northeast-1"),
    ("法兰克福", "eu-central-1"),
    ("弗吉尼亚", "us-east-1"),
    ("中国香港", "cn-hongkong"),
];

/// 连接配置文件名。
const CONNECTION_FILE: &str = "config.app.json";
/// 旧版连接配置文件名（迁移后旧文件改名为 `config.json.bak`）。
const LEGACY_CONNECTION_FILE: &str = "config.json";

/// `parameters.resolution`
pub const RESOLUTIONS: &[&str] = &["480P", "720P", "1080P"];

/// `parameters.ratio`
pub const RATIOS: &[&str] = &["adaptive", "21:9", "16:9", "4:3", "1:1", "3:4", "9:16"];

/// 模型版本：配置文件里的取值（与 API 模型名的 `-prime` 后缀对应）。
pub const VERSION_STANDARD: &str = "standard";
pub const VERSION_PRIME: &str = "prime";

/// 模型版本分段控件的选项：(显示名, 取值)。
pub const VERSIONS: &[(&str, &str)] = &[("标准版", VERSION_STANDARD), ("优速版", VERSION_PRIME)];

/// 优速版的价格与能力说明，所有模型通用。
pub const PRIME_NOTE: &str =
    "优速版任务完成速度更快，能力对齐标准版；生成成本约为标准版的 1.5 倍。";

/// 一个模型家族的能力描述。
///
/// 参数配置页（参考图 + 生成参数）完全按这里的边界渲染与校验，
/// 因此新增模型时只需要补一条 `ModelSpec`。
#[derive(Clone, Copy, Debug)]
pub struct ModelSpec {
    /// 模型家族标识，同时也是配置文件后缀（`config.<id>.json`）
    pub id: &'static str,
    /// 下拉选择器里的显示名
    pub label: &'static str,
    /// 主界面标题
    pub title: &'static str,
    /// 标题下方的一行说明
    pub hint: &'static str,
    /// 输出文件名前缀
    pub file_prefix: &'static str,
    pub duration_min: i32,
    pub duration_max: i32,
    /// 首次使用时的时长；`-1` 表示智能时长
    pub default_duration: i32,
    /// 首次使用时是否包含声音
    pub default_audio: bool,
    /// `input.prompt` 的字符上限
    pub prompt_max_chars: usize,
    /// `reference_image` 的数量上限
    pub max_images: usize,
}

pub const WAN: ModelSpec = ModelSpec {
    id: "wan3.0-video",
    label: "万相 3.0",
    title: "万相 3.0 视频生成",
    hint: "全能参考：参考图 + 提示词 → 视频",
    file_prefix: "wan3",
    duration_min: 2,
    duration_max: 30,
    default_duration: -1,
    default_audio: false,
    prompt_max_chars: 20000,
    max_images: 10,
};

pub const HAPPYWAN: ModelSpec = ModelSpec {
    id: "happywan",
    label: "HappyWan",
    title: "HappyWan 视频生成",
    hint: "全能参考：参考图 + 提示词 → 视频（最长 45 秒）",
    file_prefix: "happywan",
    duration_min: 2,
    duration_max: 45,
    default_duration: -1,
    default_audio: false,
    prompt_max_chars: 25000,
    max_images: 50,
};

/// 支持的模型家族。
pub const MODELS: &[ModelSpec] = &[WAN, HAPPYWAN];

/// 按家族标识查能力表；未知标识回落到第一个模型，保证老配置仍可打开。
pub fn model_spec(id: &str) -> &'static ModelSpec {
    MODELS
        .iter()
        .find(|spec| spec.id == id)
        .unwrap_or(&MODELS[0])
}

/// 把 API 模型名（含 `-prime` 后缀）解析成 (家族, 版本)。
pub fn spec_for_api_model(api_model: &str) -> (&'static ModelSpec, &'static str) {
    for spec in MODELS {
        if api_model == spec.id {
            return (spec, VERSION_STANDARD);
        }
        if api_model == format!("{}-prime", spec.id) {
            return (spec, VERSION_PRIME);
        }
    }
    (&MODELS[0], VERSION_STANDARD)
}

/// 连接类设置，写入 `config.app.json`。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub api_key: String,
    pub workspace_id: String,
    pub region: String,
    pub output_dir: String,
    /// 上次选中的模型家族
    pub model: String,
    /// 单实例模式：开启后重复启动只会唤醒已有窗口，不再开新进程。
    /// 只在启动时读取，改动需重启生效。
    pub single_instance: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            workspace_id: String::new(),
            region: "cn-beijing".to_string(),
            output_dir: default_output_dir(),
            model: WAN.id.to_string(),
            single_instance: false,
        }
    }
}

/// 单个模型的生成参数，写入 `config.<model>.json`。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    /// `standard` / `prime`
    pub version: String,
    pub resolution: String,
    pub ratio: String,
    /// 秒；`-1` 表示智能时长
    pub duration: i32,
    pub audio: bool,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            version: VERSION_STANDARD.to_string(),
            resolution: "1080P".to_string(),
            ratio: "adaptive".to_string(),
            // 所有模型默认智能时长
            duration: -1,
            audio: false,
        }
    }
}

fn default_output_dir() -> String {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Downloads")
        .join("wan3-videos")
        .to_string_lossy()
        .to_string()
}

impl Config {
    /// 配置目录：`%APPDATA%\ali-wan3-tool`。
    pub fn dir() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("ali-wan3-tool")
    }

    pub fn file_path() -> PathBuf {
        Self::dir().join(CONNECTION_FILE)
    }

    pub fn load() -> Self {
        Self::load_from_dir(&Self::dir())
    }

    fn load_from_dir(dir: &Path) -> Self {
        // 新配置优先：存在就直接用
        if let Ok(text) = std::fs::read_to_string(dir.join(CONNECTION_FILE))
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        {
            return Self::load_from_value(&value);
        }

        // 没有 config.app.json：把旧的 config.json 迁移过来
        if let Ok(text) = std::fs::read_to_string(dir.join(LEGACY_CONNECTION_FILE))
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        {
            Self::migrate_legacy_at(dir, &value);
            return Self::load_from_value(&value);
        }

        Self::default()
    }

    fn load_from_value(value: &serde_json::Value) -> Self {
        let mut config: Config = serde_json::from_value(value.clone()).unwrap_or_default();
        // 老配置里的 model 可能是 `wan3.0-video-prime`，统一收敛成家族标识
        config.model = model_spec(&config.model).id.to_string();
        config
    }

    /// 提示词单独存一个文件，方便直接编辑 / 备份；所有模型共用。
    pub fn prompt_file_path() -> PathBuf {
        Self::file_path()
            .parent()
            .map(|dir| dir.join("prompt.txt"))
            .unwrap_or_else(|| PathBuf::from("prompt.txt"))
    }

    pub fn load_prompt() -> String {
        Self::load_prompt_from(&Self::prompt_file_path())
    }

    pub fn save_prompt(text: &str) -> Result<()> {
        Self::save_prompt_to(&Self::prompt_file_path(), text)
    }

    pub fn load_prompt_from(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    pub fn save_prompt_to(path: &Path, text: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join(CONNECTION_FILE),
            serde_json::to_string_pretty(self)?,
        )?;
        Ok(())
    }

    /// 服务端基地址。接口只支持业务空间专属域名，业务空间 ID 不能为空。
    pub fn endpoint_base(&self) -> Result<String> {
        let workspace = self.workspace_id.trim();
        if workspace.is_empty() {
            bail!("请先填写业务空间 ID：接口仅支持业务空间专属域名");
        }
        Ok(format!(
            "https://{workspace}.{}.maas.aliyuncs.com",
            self.region
        ))
    }

    /// 把旧版 `config.json` 迁移到新布局：
    ///
    /// 1. 带 `model` 字段的老配置：模型参数拆到 `config.<model>.json`（已存在则不覆盖）
    /// 2. 连接设置写入 `config.app.json`
    /// 3. 旧文件改名为 `config.json.bak`，避免下次启动重复迁移
    fn migrate_legacy_at(dir: &Path, value: &serde_json::Value) -> Option<()> {
        if let Some(legacy_model) = value.get("model").and_then(|value| value.as_str()) {
            let (spec, version) = spec_for_api_model(legacy_model);
            let model_path = dir.join(model_file_name(spec));

            if !model_path.exists() {
                let legacy = ModelConfig {
                    version: version.to_string(),
                    resolution: value
                        .get("resolution")
                        .and_then(|value| value.as_str())
                        .unwrap_or("1080P")
                        .to_string(),
                    ratio: value
                        .get("ratio")
                        .and_then(|value| value.as_str())
                        .unwrap_or("adaptive")
                        .to_string(),
                    duration: value
                        .get("duration")
                        .and_then(|value| value.as_i64())
                        .unwrap_or(-1)
                        .clamp(i32::MIN as i64, i32::MAX as i64)
                        as i32,
                    audio: value
                        .get("audio")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                }
                .sanitize(spec);

                legacy.save_to(&model_path).ok()?;
            }
        }

        // 连接设置单独落到 config.app.json
        let mut connection: Config = serde_json::from_value(value.clone()).ok()?;
        // 老配置里的 model 可能是 `wan3.0-video-prime`，连接文件里统一存家族标识
        connection.model = model_spec(&connection.model).id.to_string();
        connection.save_to_dir(dir).ok()?;

        let legacy_path = dir.join(LEGACY_CONNECTION_FILE);
        let backup_path = dir.join("config.json.bak");
        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::rename(&legacy_path, &backup_path);

        Some(())
    }

    fn save_to_dir(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(
            dir.join(CONNECTION_FILE),
            serde_json::to_string_pretty(self)?,
        )?;
        Ok(())
    }
}

fn model_file_name(spec: &ModelSpec) -> String {
    format!("config.{}.json", spec.id)
}

impl ModelConfig {
    /// 按模型默认值新建一份配置。
    pub fn new_for(spec: &ModelSpec) -> Self {
        Self {
            version: VERSION_STANDARD.to_string(),
            resolution: "1080P".to_string(),
            ratio: "adaptive".to_string(),
            duration: spec.default_duration,
            audio: spec.default_audio,
        }
    }

    pub fn file_path(spec: &ModelSpec) -> PathBuf {
        Config::dir().join(model_file_name(spec))
    }

    pub fn load_for(spec: &ModelSpec) -> Self {
        Self::load_from(&Self::file_path(spec), spec)
    }

    pub fn load_from(path: &Path, spec: &ModelSpec) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .unwrap_or_else(|| Self::new_for(spec))
            .sanitize(spec)
    }

    pub fn save_for(&self, spec: &ModelSpec) -> Result<()> {
        self.save_to(&Self::file_path(spec))
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    /// 把超出模型能力范围的取值收敛回来（老配置、手改文件都可能越界）。
    pub fn sanitize(mut self, spec: &ModelSpec) -> Self {
        if self.version != VERSION_PRIME {
            self.version = VERSION_STANDARD.to_string();
        }
        if !RESOLUTIONS.contains(&self.resolution.as_str()) {
            self.resolution = "1080P".to_string();
        }
        if !RATIOS.contains(&self.ratio.as_str()) {
            self.ratio = "adaptive".to_string();
        }
        if self.duration != -1 {
            self.duration = self.duration.clamp(spec.duration_min, spec.duration_max);
        }
        self
    }

    /// 实际提交给接口的模型名。
    pub fn api_model(&self, spec: &ModelSpec) -> String {
        if self.version == VERSION_PRIME {
            format!("{}-prime", spec.id)
        } else {
            spec.id.to_string()
        }
    }

    /// 版本在 `VERSIONS` 里的下标。
    pub fn version_index(&self) -> usize {
        VERSIONS
            .iter()
            .position(|(_, value)| *value == self.version)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_requires_workspace() {
        let mut config = Config::default();
        assert!(config.endpoint_base().is_err());

        config.workspace_id = "  ws-123  ".to_string();
        config.region = "cn-beijing".to_string();
        assert_eq!(
            config.endpoint_base().unwrap(),
            "https://ws-123.cn-beijing.maas.aliyuncs.com"
        );
    }

    /// 配置文件缺字段时也要能读出来（向后兼容）。
    #[test]
    fn deserializes_partial_config() {
        let config: Config = serde_json::from_str(r#"{"api_key":"sk-1"}"#).unwrap();
        assert_eq!(config.api_key, "sk-1");
        assert_eq!(config.region, "cn-beijing");
        assert_eq!(config.model, WAN.id);
        assert!(!config.single_instance);
    }

    /// 提示词单独落盘，能原样读回。
    #[test]
    fn prompt_round_trips_through_its_own_file() {
        let path = std::env::temp_dir()
            .join("ali-wan3-tool-tests")
            .join("prompt.txt");

        Config::save_prompt_to(&path, "让图1里的人物转身，镜头缓慢推近").unwrap();
        assert_eq!(
            Config::load_prompt_from(&path),
            "让图1里的人物转身，镜头缓慢推近"
        );

        // 文件不存在时返回空串，不应 panic
        let missing = path.with_file_name("does-not-exist.txt");
        assert_eq!(Config::load_prompt_from(&missing), "");
    }

    /// 提示词文件与配置文件在同一目录，但不是同一个文件。
    #[test]
    fn prompt_file_lives_next_to_config() {
        let config = Config::file_path();
        let prompt = Config::prompt_file_path();
        assert_eq!(config.parent(), prompt.parent());
        assert_ne!(config, prompt);
        assert_eq!(prompt.file_name().unwrap(), "prompt.txt");
    }

    /// 所有模型首次创建都默认：无声音、智能时长、1080P。
    #[test]
    fn new_model_config_uses_shared_defaults() {
        for spec in MODELS {
            let config = ModelConfig::new_for(spec);
            assert!(!config.audio, "{} 默认应无声", spec.id);
            assert_eq!(config.duration, -1, "{} 默认应为智能时长", spec.id);
            assert_eq!(config.resolution, "1080P", "{} 默认清晰度", spec.id);
        }
    }

    /// 版本与 API 模型名一一对应。
    #[test]
    fn version_maps_to_api_model_name() {
        let standard = ModelConfig::new_for(&HAPPYWAN);
        assert_eq!(standard.api_model(&HAPPYWAN), "happywan");

        let mut prime = standard.clone();
        prime.version = VERSION_PRIME.to_string();
        assert_eq!(prime.api_model(&HAPPYWAN), "happywan-prime");
        assert_eq!(prime.api_model(&WAN), "wan3.0-video-prime");
        assert_eq!(prime.version_index(), 1);
    }

    /// 越界参数读取时自动收敛到模型允许的范围。
    #[test]
    fn sanitize_clamps_to_model_limits() {
        let config = ModelConfig {
            resolution: "4K".to_string(),
            ratio: "2:1".to_string(),
            duration: 45,
            ..ModelConfig::new_for(&WAN)
        }
        .sanitize(&WAN);

        assert_eq!(config.resolution, "1080P");
        assert_eq!(config.ratio, "adaptive");
        assert_eq!(config.duration, 30);

        let smart = ModelConfig {
            duration: -1,
            ..ModelConfig::new_for(&WAN)
        }
        .sanitize(&WAN);
        assert_eq!(smart.duration, -1);
    }

    /// 旧版 `config.json` 会被拆成 `config.app.json` + `config.<model>.json`，
    /// 原文件改名为 `config.json.bak`。
    #[test]
    fn legacy_config_is_split_into_app_and_model_files() {
        let dir = std::env::temp_dir()
            .join("ali-wan3-tool-tests")
            .join("migrate");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let legacy = serde_json::json!({
            "api_key": "sk-1",
            "workspace_id": "ws-1",
            "model": "wan3.0-video-prime",
            "resolution": "720P",
            "ratio": "9:16",
            "duration": 45,
            "audio": true
        });
        std::fs::write(
            dir.join(LEGACY_CONNECTION_FILE),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();

        let config = Config::load_from_dir(&dir);
        assert_eq!(config.api_key, "sk-1");
        assert_eq!(config.workspace_id, "ws-1");
        assert_eq!(config.model, "wan3.0-video");

        // 模型参数落到自己的文件，越界时长被收敛
        let spec = model_spec("wan3.0-video");
        let model_config = ModelConfig::load_from(&dir.join(model_file_name(spec)), spec);
        assert_eq!(model_config.version, VERSION_PRIME);
        assert_eq!(model_config.resolution, "720P");
        assert_eq!(model_config.ratio, "9:16");
        // wan 3.0 上限 30 秒，旧配置的 45 被收敛
        assert_eq!(model_config.duration, 30);
        assert!(model_config.audio);

        // 连接设置写进 config.app.json，且只剩连接字段
        let cleaned: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join(CONNECTION_FILE)).unwrap())
                .unwrap();
        assert_eq!(cleaned["api_key"], "sk-1");
        assert_eq!(cleaned["model"], "wan3.0-video");
        assert!(cleaned.get("resolution").is_none());
        assert!(cleaned.get("duration").is_none());

        // 旧文件已改名为备份，不会重复迁移
        assert!(!dir.join(LEGACY_CONNECTION_FILE).exists());
        assert!(dir.join("config.json.bak").exists());
    }
}
