use diskseek::{
    config,
    ipc::{self, Conn},
    json::{self, Json},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub state: String,
    pub count: u64,
    pub fresh: bool,
    pub progress: Option<TaskProgress>,
    pub reason: Option<String>,
    pub generation: u64,
    pub browse_and_kind_filter: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskProgress {
    pub stage: String,
    pub percent: Option<f64>,
    pub processed: u64,
    pub elapsed_secs: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    All,
    Files,
    Folders,
}

impl Kind {
    /// 从参数表取出可取值的键。
    fn param(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Files => Some("file"),
            Self::Folders => Some("folder"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub path: String,
    pub name: String,
    pub dir: String,
    pub size: Option<u64>,
    pub modified: i64,
}

#[derive(Debug)]
pub struct Page {
    pub total: u64,
    pub fresh: bool,
    pub rows: Vec<Row>,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    /// 按错误码和说明构造失败。
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Clone)]
pub struct Client {
    pub socket: String,
    pub config_path: Option<String>,
    pub attach_only: bool,
}

impl Client {
    /// 解析界面启动参数并读取配置。
    /// # Errors
    /// 服务返回错误码时转成界面失败。
    pub fn from_args(args: &[String]) -> Result<Self, Failure> {
        let mut config_path = None;
        let mut socket = None;
        let mut args = args.iter().cloned();
        while let Some(arg) = args.next() {
            let destination = match arg.as_str() {
                "--config" => &mut config_path,
                "--socket" => &mut socket,
                _ => {
                    return Err(Failure::new(
                        "INVALID_ARGUMENT",
                        format!("无法识别的参数：{arg}"),
                    ));
                }
            };
            let value = args
                .next()
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| Failure::new("INVALID_ARGUMENT", format!("{arg} 需要一个路径")))?;
            *destination = Some(value);
        }
        let cfg = config::load_readonly(config_path.as_deref())
            .map_err(|e| Failure::new(e.code, e.message))?;
        let attach_only = socket.is_some();
        let socket = match socket {
            Some(path) => {
                diskseek::data::expand(&path).map_err(|e| Failure::new(e.code, e.message))?
            }
            None => cfg.socket_path,
        };
        Ok(Self {
            socket,
            config_path: config_path.map(|_| cfg.config_path),
            attach_only,
        })
    }

    /// 向服务发送一次请求并解析响应。
    fn request(&self, fields: Vec<(String, Json)>) -> Result<Json, Failure> {
        let mut conn = ipc::client(&self.socket).map_err(|e| Failure::new(e.code, e.message))?;
        conn.write_line(&Json::O(fields).text())
            .map_err(|e| Failure::new("IPC_ERROR", format!("请求发送失败：{e}")))?;
        let reply = conn
            .read_line()
            .map_err(|e| Failure::new("IPC_ERROR", format!("读取响应失败：{e}")))?
            .ok_or_else(|| Failure::new("IPC_ERROR", "后端没有返回结果"))?;
        decode_reply(&reply)
    }

    /// 查询服务状态。
    /// # Errors
    /// 服务返回错误码时转成界面失败。
    pub fn status(&self) -> Result<Status, Failure> {
        let v = self.request(vec![("op".into(), Json::S("status".into()))])?;
        let progress = flag(&v, "progress_active")?.then(|| {
            let stage = v
                .get("progress_stage")
                .and_then(Json::as_str)
                .unwrap_or("正在更新");
            let pct = v
                .get("reconcile_progress")
                .and_then(Json::as_f64)
                .unwrap_or_default();
            let determinate = v.get("progress_determinate").and_then(Json::as_bool).unwrap_or(pct > 0.0);
            TaskProgress {
                stage: stage.to_owned(),
                percent: determinate.then_some(pct.clamp(0.0, 100.0)),
                processed: number(&v, "progress_processed").unwrap_or_default(),
                elapsed_secs: number(&v, "progress_elapsed_secs").unwrap_or_default(),
            }
        });
        Ok(Status {
            state: text(&v, "state")?,
            count: number(&v, "file_count")?,
            fresh: flag(&v, "fresh")?,
            progress,
            reason: optional_text(&v, "degraded_reason"),
            generation: number(&v, "last_reconcile_at")?,
            browse_and_kind_filter: v
                .get("browse_and_kind_filter")
                .and_then(Json::as_bool)
                .unwrap_or(false),
        })
    }

    /// 请求服务重新对账。
    /// # Errors
    /// 服务返回错误码时转成界面失败。
    pub fn rescan(&self) -> Result<(), Failure> {
        self.request(vec![("op".into(), Json::S("rescan".into()))])
            .map(|_| ())
    }

    /// 按关键词、游标与类型发起搜索。
    pub fn search(
        &self,
        query: String,
        cursor: Option<String>,
        kind: Kind,
    ) -> Result<Page, Failure> {
        let request = |fields| self.request(fields).and_then(|reply| parse_page(&reply));
        request_page(query, cursor, kind, request)
    }
}

/// 请求一页结果。
fn request_page(
    query: String,
    cursor: Option<String>,
    kind: Kind,
    mut request: impl FnMut(Vec<(String, Json)>) -> Result<Page, Failure>,
) -> Result<Page, Failure> {
    let blank = query.is_empty();
    match request(page_request(query, cursor.clone(), kind)) {
        Err(error) if blank && kind == Kind::All && error.code == "UNKNOWN_OP" => {
            // Old workers understand regex search. The start anchor matches any
            // filename (including Unicode); server-side totals and cursors still apply.
            let mut fields = page_request("^".into(), cursor, Kind::All);
            fields.push(("regex".into(), Json::B(true)));
            fields.push(("case_sensitive".into(), Json::B(true)));
            request(fields)
        }
        other => other,
    }
}

/// 组装分页搜索的请求字段。
fn page_request(query: String, cursor: Option<String>, kind: Kind) -> Vec<(String, Json)> {
    let mut fields = vec![("limit".into(), Json::U(200))];
    if query.is_empty() {
        fields.push(("op".into(), Json::S("browse".into())));
    } else {
        fields.push(("op".into(), Json::S("search".into())));
        fields.push(("text".into(), Json::S(query)));
    }
    if let Some(cursor) = cursor {
        fields.push(("cursor".into(), Json::S(cursor)));
    }
    if let Some(kind) = kind.param() {
        fields.push(("kind".into(), Json::S(kind.into())));
    }
    fields
}

/// 解析服务响应，错误时转成失败。
fn decode_reply(reply: &str) -> Result<Json, Failure> {
    let v = json::parse(reply).map_err(|_| invalid("JSON"))?;
    if !flag(&v, "ok")? {
        let error = v.get("error").ok_or_else(|| invalid("error"))?;
        return Err(Failure::new(text(error, "code")?, text(error, "message")?));
    }
    if number(&v, "v")? != 1 {
        return Err(Failure::new("PROTOCOL", "本地协议版本不兼容"));
    }
    Ok(v)
}

/// 把响应解析成结果页。
fn parse_page(v: &Json) -> Result<Page, Failure> {
    let Some(Json::A(items)) = v.get("items") else {
        return Err(invalid("items"));
    };
    let rows = items
        .iter()
        .map(|r| {
            let is_dir = flag(r, "is_dir")?;
            let modified = r
                .get("mtime")
                .and_then(Json::as_i64)
                .ok_or_else(|| invalid("mtime"))?;
            Ok(Row {
                path: text(r, "path")?,
                name: text(r, "name")?,
                dir: text(r, "dir")?,
                size: if is_dir {
                    None
                } else {
                    Some(number(r, "size")?)
                },
                modified,
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    Ok(Page {
        total: number(v, "total")?,
        fresh: flag(v, "fresh")?,
        rows,
        cursor: optional_text(v, "cursor"),
    })
}

/// 构造非法参数失败。
fn invalid(field: &str) -> Failure {
    Failure::new("PROTOCOL", format!("后端响应字段无效：{field}"))
}
/// 取可选字符串字段。
fn optional_text(v: &Json, key: &str) -> Option<String> {
    v.get(key).and_then(Json::as_str).map(str::to_owned)
}
/// 取必填字符串字段。
fn text(v: &Json, key: &str) -> Result<String, Failure> {
    optional_text(v, key).ok_or_else(|| invalid(key))
}
/// 取布尔字段。
fn flag(v: &Json, key: &str) -> Result<bool, Failure> {
    v.get(key)
        .and_then(Json::as_bool)
        .ok_or_else(|| invalid(key))
}
/// 取整数字段。
fn number(v: &Json, key: &str) -> Result<u64, Failure> {
    match v.get(key) {
        Some(Json::U(n)) => Ok(*n),
        Some(Json::I(n)) if *n >= 0 => Ok(*n as u64),
        _ => Err(invalid(key)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证空关键词浏览与游标。
    fn blank_query_browses_and_keeps_its_pagination_cursor() {
        let request = Json::O(page_request(
            String::new(),
            Some("E:/素材".into()),
            Kind::All,
        ));
        assert_eq!(text(&request, "op").unwrap(), "browse");
        assert_eq!(text(&request, "cursor").unwrap(), "E:/素材");
        assert!(request.get("text").is_none());
        let request = Json::O(page_request("素材".into(), None, Kind::Folders));
        assert_eq!(text(&request, "op").unwrap(), "search");
        assert_eq!(text(&request, "text").unwrap(), "素材");
        assert_eq!(text(&request, "kind").unwrap(), "folder");
    }

    #[test]
    /// 验证旧服务降级时不重启。
    fn old_worker_falls_back_without_restarting_or_losing_cursor() {
        let mut calls = 0;
        let page = request_page(
            String::new(),
            Some("D:/旧游标".into()),
            Kind::All,
            |fields| {
                let req = Json::O(fields);
                calls += 1;
                assert_eq!(text(&req, "cursor").unwrap(), "D:/旧游标");
                if calls == 1 {
                    assert_eq!(text(&req, "op").unwrap(), "browse");
                    Err(Failure::new("UNKNOWN_OP", "old worker"))
                } else {
                    assert_eq!(text(&req, "op").unwrap(), "search");
                    assert!(flag(&req, "regex").unwrap());
                    let regex = diskseek::regex::compile(&text(&req, "text").unwrap()).unwrap();
                    assert!(regex.is_match("设计稿.pdf"));
                    Ok(Page {
                        total: 42,
                        fresh: true,
                        rows: Vec::new(),
                        cursor: Some("E:/新游标".into()),
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(page.total, 42);
        assert_eq!(page.cursor.as_deref(), Some("E:/新游标"));
    }

    #[test]
    /// 验证结果解析含中文路径。
    fn search_parses_total_cursor_and_utf8_rows() {
        let reply = decode_reply(r#"{"ok":true,"v":1,"fresh":false,"total":40,"cursor":"D:/素材/雪.txt","items":[{"path":"D:/素材/雪.txt","dir":"D:/素材","name":"雪.txt","is_dir":false,"size":12,"mtime":0}]}"#).unwrap();
        let page = parse_page(&reply).unwrap();
        assert!(!page.fresh);
        assert_eq!(page.total, 40);
        assert_eq!(page.rows[0].name, "雪.txt");
        assert_eq!(page.cursor.as_deref(), Some("D:/素材/雪.txt"));
    }

    #[cfg(windows)]
    #[test]
    /// 验证经管道查询中文与游标。
    fn queries_windows_pipe_with_utf8_and_cursor() {
        use diskseek::ipc::Listen as _;
        use std::{
            thread,
            time::{Duration, Instant},
        };

        let socket = format!("ui-protocol-test-{}", std::process::id());
        let mut server = ipc::server(&socket).unwrap();
        let client = thread::spawn(move || {
            Client {
                socket,
                config_path: None,
                attach_only: true,
            }
            .search("素材".into(), Some("D:/旧.txt".into()), Kind::All)
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut conn = loop {
            match server.accept() {
                Ok(conn) => break conn,
                Err(error) => {
                    assert!(Instant::now() < deadline, "{error}");
                    thread::yield_now();
                }
            }
        };
        let request = json::parse(&conn.read_line().unwrap().unwrap()).unwrap();
        assert_eq!(text(&request, "op").unwrap(), "search");
        assert_eq!(text(&request, "text").unwrap(), "素材");
        assert_eq!(text(&request, "cursor").unwrap(), "D:/旧.txt");
        conn.write_line(r#"{"ok":true,"v":1,"fresh":true,"total":0,"items":[]}"#)
            .unwrap();
        let response = client.join().unwrap().unwrap();
        assert!(response.fresh);
        assert_eq!(response.total, 0);
    }

    #[test]
    /// 验证服务错误不被当成空结果。
    fn service_errors_are_not_treated_as_empty_results() {
        let result = decode_reply(
            r#"{"ok":false,"error":{"code":"INDEX_BUILDING","message":"正在建索引"}}"#,
        );
        assert_eq!(result.err().unwrap().code, "INDEX_BUILDING");
    }
}
