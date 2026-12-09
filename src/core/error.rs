use crate::json::Json;

#[derive(Debug)]
pub struct AppError {
    pub code: &'static str,
    pub message: String,
}

impl AppError {
    /// 按错误码和说明构造应用错误。
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    /// 给出进程退出码，供 CLI 使用。
    pub fn exit_code(&self) -> i32 {
        match self.code {
            "INVALID_ARGUMENT" | "CONFIG_INVALID" | "CONFIG_UNSUPPORTED" => 2,
            "SNAPSHOT_MISSING" | "SNAPSHOT_CORRUPT" => 3,
            "PERMISSION_DENIED" => 4,
            "NEED_FULL_RESCAN" => 5,
            _ => 1,
        }
    }

    /// 把错误序列化成单行 JSON 响应。
    pub fn to_json(&self) -> String {
        Json::O(vec![
            ("ok".into(), Json::B(false)),
            ("v".into(), Json::U(1)),
            ("error".into(), Json::O(vec![
                ("code".into(), Json::S(self.code.into())),
                ("message".into(), Json::S(self.message.clone())),
            ])),
        ]).text()
    }
}

pub type Result<T> = std::result::Result<T, AppError>;
