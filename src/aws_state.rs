use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

// ── データ型 ──────────────────────────────────────────────────────────────────

pub struct Ec2Instance {
    pub instance_id: String,
    pub name: String,
    pub instance_type: String,
    pub state: String,
    /// CloudWatch から取得した CPU 使用率の時系列（古い順）
    pub cpu_history: Vec<f64>,
}

impl Ec2Instance {
    pub fn current_cpu(&self) -> f64 {
        self.cpu_history.last().copied().unwrap_or(0.0)
    }
    /// Name タグがあればそれを、なければ instance_id を返す
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() { &self.instance_id } else { &self.name }
    }
}

enum AwsMsg {
    Loading,
    Data(Vec<Ec2Instance>),
    Error(String),
}

// ── AWS プロファイル ──────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct AwsProfile {
    pub name: String,
    pub enabled: bool,
}

/// ~/.aws/config の [profile ...] / [default] ブロックを読み込む
pub fn load_profiles() -> Vec<AwsProfile> {
    let content = match std::fs::read_to_string(aws_config_path()) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let mut profiles = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line == "[default]" {
            profiles.push(AwsProfile { name: "default".to_string(), enabled: true });
        } else if let Some(rest) = line.strip_prefix("[profile ") {
            if let Some(name) = rest.strip_suffix(']') {
                profiles.push(AwsProfile { name: name.trim().to_string(), enabled: true });
            }
        }
    }
    profiles
}

// ── SSO セッション ────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct SsoSession {
    pub name: String,
    #[allow(dead_code)]
    pub start_url: String,
    pub region: String,
    /// トークンが有効かどうか
    pub active: bool,
    /// 人間が読める状態テキスト（例: "expires in 1h23m" / "Expired" / "Not authenticated"）
    pub status: String,
}

// ── ポーラー ──────────────────────────────────────────────────────────────────

pub struct AwsPoller {
    rx: Receiver<AwsMsg>,
    pub instances: Vec<Ec2Instance>,
    pub loading: bool,
    pub error: Option<String>,
    pub selected_id: Option<String>,
    pub sso_sessions: Vec<SsoSession>,
    pub selected_sso_idx: Option<usize>,
    last_sso_refresh: Instant,
}

impl AwsPoller {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();

        // 起動時に Loading を送信してすぐにバックグラウンドスレッドで取得開始
        tx.send(AwsMsg::Loading).ok();

        thread::spawn(move || loop {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(fetch_all()));

            match result {
                Ok(instances) => { tx.send(AwsMsg::Data(instances)).ok(); }
                Err(e) => { tx.send(AwsMsg::Error(e)).ok(); }
            }

            thread::sleep(Duration::from_secs(60));
        });

        Self {
            rx,
            instances: Vec::new(),
            loading: true,
            error: None,
            selected_id: None,
            sso_sessions: load_sso_sessions(),
            selected_sso_idx: None,
            last_sso_refresh: Instant::now(),
        }
    }

    /// メインループから毎フレーム呼び出してバックグラウンドの更新を受け取る
    pub fn poll(&mut self) {
        // SSO セッションはローカルファイルなので 10 秒ごとに更新
        if self.last_sso_refresh.elapsed() >= Duration::from_secs(10) {
            self.sso_sessions = load_sso_sessions();
            self.last_sso_refresh = Instant::now();
        }

        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                AwsMsg::Loading => {
                    self.loading = true;
                    self.error = None;
                }
                AwsMsg::Data(instances) => {
                    // 選択中インスタンスが消えていたら解除
                    if let Some(ref id) = self.selected_id {
                        if !instances.iter().any(|i| &i.instance_id == id) {
                            self.selected_id = None;
                        }
                    }
                    self.instances = instances;
                    self.loading = false;
                    self.error = None;
                }
                AwsMsg::Error(e) => {
                    self.loading = false;
                    self.error = Some(e);
                }
            }
        }
    }

    pub fn selected_instance(&self) -> Option<&Ec2Instance> {
        self.selected_id
            .as_ref()
            .and_then(|id| self.instances.iter().find(|i| &i.instance_id == id))
    }
}

// ── AWS API 呼び出し（非同期） ────────────────────────────────────────────────

async fn fetch_all() -> Result<Vec<Ec2Instance>, String> {
    use aws_config::meta::region::RegionProviderChain;
    let region_provider = RegionProviderChain::default_provider().or_else("ap-northeast-1");
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(region_provider)
        .load()
        .await;
    let ec2 = aws_sdk_ec2::Client::new(&config);
    let cw = aws_sdk_cloudwatch::Client::new(&config);

    let resp = ec2
        .describe_instances()
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let now = std::time::SystemTime::now();
    let start = now - Duration::from_secs(7200); // 過去 2 時間

    let mut instances = Vec::new();

    for reservation in resp.reservations() {
        for inst in reservation.instances() {
            let id = inst.instance_id().unwrap_or("").to_string();

            let name = inst
                .tags()
                .iter()
                .find(|t| t.key() == Some("Name"))
                .and_then(|t| t.value())
                .unwrap_or("")
                .to_string();

            let itype = inst
                .instance_type()
                .map(|t| t.as_str().to_string())
                .unwrap_or_else(|| "-".to_string());

            let state = inst
                .state()
                .and_then(|s| s.name())
                .map(|n| n.as_str().to_string())
                .unwrap_or_else(|| "unknown".to_string());

            let cpu_history = fetch_cpu_history(&cw, &id, start, now)
                .await
                .unwrap_or_default();

            instances.push(Ec2Instance {
                instance_id: id,
                name,
                instance_type: itype,
                state,
                cpu_history,
            });
        }
    }

    // 現在 CPU 降順
    instances.sort_by(|a, b| {
        b.current_cpu()
            .partial_cmp(&a.current_cpu())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(instances)
}

async fn fetch_cpu_history(
    cw: &aws_sdk_cloudwatch::Client,
    instance_id: &str,
    start: std::time::SystemTime,
    end: std::time::SystemTime,
) -> Result<Vec<f64>, String> {
    use aws_sdk_cloudwatch::primitives::DateTime;
    use aws_sdk_cloudwatch::types::{Dimension, Statistic};

    let dim = Dimension::builder()
        .name("InstanceId")
        .value(instance_id)
        .build();

    let resp = cw
        .get_metric_statistics()
        .namespace("AWS/EC2")
        .metric_name("CPUUtilization")
        .dimensions(dim)
        .start_time(DateTime::from(start))
        .end_time(DateTime::from(end))
        .period(300) // 5 分間隔
        .statistics(Statistic::Average)
        .send()
        .await
        .map_err(|e| e.to_string())?;

    let mut points: Vec<(i64, f64)> = resp
        .datapoints()
        .iter()
        .filter_map(|dp| Some((dp.timestamp()?.secs(), dp.average()?)))
        .collect();

    points.sort_by_key(|&(ts, _)| ts);
    Ok(points.into_iter().map(|(_, v)| v).collect())
}

// ── SSO セッション読み込み ─────────────────────────────────────────────────────

fn home_dir() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
}

fn aws_config_path() -> std::path::PathBuf {
    std::env::var("AWS_CONFIG_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".aws").join("config"))
}

fn sso_cache_dir() -> std::path::PathBuf {
    home_dir().join(".aws").join("sso").join("cache")
}

/// ~/.aws/config の [sso-session ...] ブロックを読み込む
fn parse_sso_config() -> Vec<(String, String, String)> {
    let content = match std::fs::read_to_string(aws_config_path()) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let mut sessions: Vec<(String, String, String)> = Vec::new();
    let mut in_sso = false;
    let mut name = String::new();
    let mut start_url = String::new();
    let mut region = String::new();

    let flush = |sessions: &mut Vec<_>, name: &str, url: &str, region: &str| {
        if !name.is_empty() && !url.is_empty() {
            sessions.push((name.to_string(), url.to_string(), region.to_string()));
        }
    };

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if in_sso { flush(&mut sessions, &name, &start_url, &region); }
            in_sso = false;
            name.clear(); start_url.clear(); region.clear();
            if let Some(rest) = line.strip_prefix("[sso-session ") {
                if let Some(n) = rest.strip_suffix(']') {
                    in_sso = true;
                    name = n.trim().to_string();
                }
            }
        } else if in_sso {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "sso_start_url" => start_url = v.trim().to_string(),
                    "sso_region"    => region    = v.trim().to_string(),
                    _ => {}
                }
            }
        }
    }
    if in_sso { flush(&mut sessions, &name, &start_url, &region); }
    sessions
}

/// ~/.aws/sso/cache/ のトークンファイルを読み、startUrl ごとのアクティブ状態を返す
/// 同一 URL に複数ファイルがある場合は有効期限が最も遅いものを採用する
fn load_sso_cache() -> HashMap<String, (bool, String)> {
    // url -> (active, status, expires_secs)
    let mut map: HashMap<String, (bool, String, i64)> = HashMap::new();
    let Ok(entries) = std::fs::read_dir(sso_cache_dir()) else {
        return map.into_iter().map(|(k, (a, s, _))| (k, (a, s))).collect();
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
        let Ok(content) = std::fs::read_to_string(&path) else { continue };

        // accessToken があるファイルのみ対象（registration キャッシュは除外）
        if !content.contains("\"accessToken\"") { continue; }

        if let (Some(url), Some(expires)) = (
            extract_json_str(&content, "startUrl"),
            extract_json_str(&content, "expiresAt"),
        ) {
            let expires_secs = parse_expires_secs(&expires);
            let (active, status) = check_expiry(&expires);
            // 同一 URL の場合は有効期限が遅い方（expires_secs が大きい）を優先
            let should_insert = match map.get(&url) {
                None => true,
                Some((_, _, existing_secs)) => expires_secs > *existing_secs,
            };
            if should_insert {
                map.insert(url, (active, status, expires_secs));
            }
        }
    }
    map.into_iter().map(|(k, (a, s, _))| (k, (a, s))).collect()
}

/// 有効期限文字列を Unix タイムスタンプ（秒）に変換（比較用）
fn parse_expires_secs(expires_at: &str) -> i64 {
    let normalized = expires_at.trim_matches('"').replace("UTC", "Z");
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// JSON 文字列から "key": "value" を素朴に抽出
fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{}\"", key);
    let pos = json.find(&pattern)?;
    let after = &json[pos + pattern.len()..];
    let colon = after.find(':')?;
    let val = after[colon + 1..].trim_start();
    if val.starts_with('"') {
        let end = val[1..].find('"')?;
        Some(val[1..end + 1].to_string())
    } else {
        None
    }
}

/// expiresAt 文字列を解析してアクティブ判定と人間可読ステータスを返す
fn check_expiry(expires_at: &str) -> (bool, String) {
    // AWS SSO cache は "2024-01-15T10:30:00UTC" や "...Z" など複数フォーマットを使う
    let normalized = expires_at.trim_matches('"').replace("UTC", "Z");

    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        let now = chrono::Utc::now();
        let diff = dt.signed_duration_since(now);
        if diff.num_seconds() <= 0 {
            (false, "Expired".to_string())
        } else {
            let h = diff.num_hours();
            let m = diff.num_minutes() % 60;
            let until = if h > 0 { format!("{}h {}m remaining", h, m) } else { format!("{}m remaining", m) };
            (true, until)
        }
    } else {
        (false, "Unknown expiry".to_string())
    }
}

/// SSO セッション一覧を構築（config + cache の突き合わせ）
fn load_sso_sessions() -> Vec<SsoSession> {
    let config_entries = parse_sso_config();
    let token_map = load_sso_cache();

    config_entries.into_iter().map(|(name, url, region)| {
        let (active, status) = token_map
            .get(&url)
            .cloned()
            .unwrap_or((false, "Not authenticated".to_string()));
        SsoSession { name, start_url: url, region, active, status }
    }).collect()
}

// ── S3 バケット ───────────────────────────────────────────────────────────────

pub struct S3BucketEntry {
    pub name: String,
    pub profile: String,
    pub creation_date: String,
}

enum S3Msg {
    Loading,
    Data(Vec<S3BucketEntry>),
    Error(String),
    CreateResult(Result<String, String>),
    DeleteResult(Result<String, String>),
}

pub struct S3Fetcher {
    pub buckets: Vec<S3BucketEntry>,
    pub loading: bool,
    pub error: Option<String>,
    /// バケット作成結果メッセージ（Ok = 成功, Err = エラー文字列）
    pub create_msg: Option<Result<String, String>>,
    last_profiles: Vec<String>,
    tx: Sender<S3Msg>,
    rx: Receiver<S3Msg>,
}

impl S3Fetcher {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { buckets: Vec::new(), loading: false, error: None, create_msg: None, last_profiles: Vec::new(), tx, rx }
    }

    /// 有効プロファイルのバケット一覧を非同期で取得開始
    pub fn start(&mut self, profile_names: Vec<String>) {
        self.loading = true;
        self.error = None;
        self.buckets = Vec::new();
        self.create_msg = None;
        self.last_profiles = profile_names.clone();

        let tx = self.tx.clone();
        tx.send(S3Msg::Loading).ok();

        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(fetch_s3_buckets(profile_names)));
            match result {
                Ok(buckets) => { tx.send(S3Msg::Data(buckets)).ok(); }
                Err(e)      => { tx.send(S3Msg::Error(e)).ok(); }
            }
        });
    }

    /// バケットを削除し、完了後に一覧を再取得する
    pub fn start_delete(&mut self, profile: String, bucket_name: String) {
        self.create_msg = None;
        let tx = self.tx.clone();
        let profiles = self.last_profiles.clone();
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(delete_s3_bucket(profile, bucket_name)));
            tx.send(S3Msg::DeleteResult(result.clone())).ok();
            if result.is_ok() {
                let reload = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())
                    .and_then(|rt| rt.block_on(fetch_s3_buckets(profiles)));
                match reload {
                    Ok(buckets) => { tx.send(S3Msg::Data(buckets)).ok(); }
                    Err(e)      => { tx.send(S3Msg::Error(e)).ok(); }
                }
            }
        });
    }

    /// バケットを作成し、完了後に一覧を再取得する
    pub fn start_create(&mut self, profile: String, bucket_name: String) {
        self.create_msg = None;
        let tx = self.tx.clone();
        let profiles = self.last_profiles.clone();
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(create_s3_bucket(profile, bucket_name)));
            tx.send(S3Msg::CreateResult(result.clone())).ok();
            // 成功時は一覧を再取得
            if result.is_ok() {
                let reload = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())
                    .and_then(|rt| rt.block_on(fetch_s3_buckets(profiles)));
                match reload {
                    Ok(buckets) => { tx.send(S3Msg::Data(buckets)).ok(); }
                    Err(e)      => { tx.send(S3Msg::Error(e)).ok(); }
                }
            }
        });
    }

    pub fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                S3Msg::Loading              => { self.loading = true; self.error = None; }
                S3Msg::Data(buckets)        => { self.buckets = buckets; self.loading = false; }
                S3Msg::Error(e)             => { self.error = Some(e); self.loading = false; }
                S3Msg::CreateResult(result) => { self.create_msg = Some(result); }
                S3Msg::DeleteResult(result) => { self.create_msg = Some(result); }
            }
        }
    }
}

// ── S3 オブジェクト ────────────────────────────────────────────────────────────

pub struct S3ObjectEntry {
    pub key: String,
    pub size: String,
    pub last_modified: String,
}

enum S3ObjectMsg {
    Loading,
    Data(Vec<S3ObjectEntry>),
    Error(String),
}

pub struct S3ObjectFetcher {
    pub objects: Vec<S3ObjectEntry>,
    pub loading: bool,
    pub error: Option<String>,
    pub bucket: String,
    pub profile: String,
    tx: Sender<S3ObjectMsg>,
    rx: Receiver<S3ObjectMsg>,
}

impl S3ObjectFetcher {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { objects: Vec::new(), loading: false, error: None, bucket: String::new(), profile: String::new(), tx, rx }
    }

    pub fn start(&mut self, profile: String, bucket: String) {
        self.loading = true;
        self.error = None;
        self.objects = Vec::new();
        self.bucket = bucket.clone();
        self.profile = profile.clone();
        let tx = self.tx.clone();
        tx.send(S3ObjectMsg::Loading).ok();
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(fetch_s3_objects(profile, bucket)));
            match result {
                Ok(objects) => { tx.send(S3ObjectMsg::Data(objects)).ok(); }
                Err(e)      => { tx.send(S3ObjectMsg::Error(e)).ok(); }
            }
        });
    }

    pub fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                S3ObjectMsg::Loading       => { self.loading = true; self.error = None; }
                S3ObjectMsg::Data(objects) => { self.objects = objects; self.loading = false; }
                S3ObjectMsg::Error(e)      => { self.error = Some(e); self.loading = false; }
            }
        }
    }
}

fn format_size(bytes: i64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.2} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    }
}

async fn fetch_s3_objects(profile: String, bucket: String) -> Result<Vec<S3ObjectEntry>, String> {
    use aws_config::meta::region::RegionProviderChain;
    use aws_config::Region;

    // まずデフォルトリージョンでクライアントを作り、バケットの実際のリージョンを取得
    let region_provider = RegionProviderChain::default_provider().or_else("us-east-1");
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .profile_name(profile.as_str())
        .region(region_provider)
        .load()
        .await;
    let s3 = aws_sdk_s3::Client::new(&config);

    let bucket_region = match s3.get_bucket_location().bucket(&bucket).send().await {
        Ok(loc) => {
            let c = loc.location_constraint().map(|c| c.as_str()).unwrap_or("");
            if c.is_empty() { "us-east-1".to_string() } else { c.to_string() }
        }
        Err(_) => "us-east-1".to_string(),
    };

    // バケットの実際のリージョンでクライアントを再作成
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .profile_name(profile.as_str())
        .region(Region::new(bucket_region))
        .load()
        .await;
    let s3 = aws_sdk_s3::Client::new(&config);

    let mut objects = Vec::new();
    let mut continuation: Option<String> = None;

    loop {
        let mut req = s3.list_objects_v2().bucket(&bucket);
        if let Some(ref token) = continuation {
            req = req.continuation_token(token);
        }
        match req.send().await {
            Ok(resp) => {
                for obj in resp.contents() {
                    objects.push(S3ObjectEntry {
                        key: obj.key().unwrap_or("-").to_string(),
                        size: format_size(obj.size().unwrap_or(0)),
                        last_modified: obj.last_modified()
                            .map(|d| d.fmt(aws_sdk_s3::primitives::DateTimeFormat::DateTime)
                                      .unwrap_or_else(|_| "-".to_string()))
                            .unwrap_or_else(|| "-".to_string()),
                    });
                }
                if resp.is_truncated().unwrap_or(false) && objects.len() < 1000 {
                    continuation = resp.next_continuation_token().map(|s| s.to_string());
                } else {
                    break;
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }

    Ok(objects)
}

async fn delete_s3_bucket(profile: String, bucket_name: String) -> Result<String, String> {
    use aws_config::meta::region::RegionProviderChain;
    use aws_config::Region;

    let region_provider = RegionProviderChain::default_provider().or_else("us-east-1");
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .profile_name(profile.as_str())
        .region(region_provider)
        .load()
        .await;
    let s3 = aws_sdk_s3::Client::new(&config);

    // バケットの実際のリージョンを取得してから削除
    let bucket_region = match s3.get_bucket_location().bucket(&bucket_name).send().await {
        Ok(loc) => {
            let c = loc.location_constraint().map(|c| c.as_str()).unwrap_or("");
            if c.is_empty() { "us-east-1".to_string() } else { c.to_string() }
        }
        Err(_) => config.region().map(|r| r.as_ref().to_string()).unwrap_or_else(|| "us-east-1".to_string()),
    };

    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .profile_name(profile.as_str())
        .region(Region::new(bucket_region))
        .load()
        .await;
    let s3 = aws_sdk_s3::Client::new(&config);

    s3.delete_bucket().bucket(&bucket_name).send().await
        .map(|_| format!("Deleted '{}'", bucket_name))
        .map_err(|e| e.to_string())
}

async fn create_s3_bucket(profile: String, bucket_name: String) -> Result<String, String> {
    use aws_config::meta::region::RegionProviderChain;
    use aws_sdk_s3::types::{BucketLocationConstraint, CreateBucketConfiguration};

    let region_provider = RegionProviderChain::default_provider().or_else("ap-northeast-1");
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .profile_name(profile.as_str())
        .region(region_provider)
        .load()
        .await;

    let region = config.region()
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| "ap-northeast-1".to_string());

    let s3 = aws_sdk_s3::Client::new(&config);

    let mut req = s3.create_bucket().bucket(&bucket_name);
    // us-east-1 は LocationConstraint 不要、それ以外は必須
    if region != "us-east-1" {
        let cfg = CreateBucketConfiguration::builder()
            .location_constraint(BucketLocationConstraint::from(region.as_str()))
            .build();
        req = req.create_bucket_configuration(cfg);
    }

    req.send().await
        .map(|_| format!("Created '{}' in {} (profile: {})", bucket_name, region, profile))
        .map_err(|e| e.to_string())
}

async fn fetch_s3_buckets(profile_names: Vec<String>) -> Result<Vec<S3BucketEntry>, String> {
    use aws_config::meta::region::RegionProviderChain;

    let mut all_buckets = Vec::new();

    for profile in &profile_names {
        // プロファイルにリージョン未設定の場合は ap-northeast-1 をフォールバックとして使用
        let region_provider = RegionProviderChain::default_provider()
            .or_else("ap-northeast-1");

        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .profile_name(profile.as_str())
            .region(region_provider)
            .load()
            .await;
        let s3 = aws_sdk_s3::Client::new(&config);

        match s3.list_buckets().send().await {
            Ok(resp) => {
                for bucket in resp.buckets() {
                    all_buckets.push(S3BucketEntry {
                        name: bucket.name().unwrap_or("-").to_string(),
                        profile: profile.clone(),
                        creation_date: bucket.creation_date()
                            .map(|d| d.fmt(aws_sdk_s3::primitives::DateTimeFormat::DateTime)
                                      .unwrap_or_else(|_| "-".to_string()))
                            .unwrap_or_else(|| "-".to_string()),
                    });
                }
            }
            Err(e) => {
                all_buckets.push(S3BucketEntry {
                    name: format!("(error: {})", e),
                    profile: profile.clone(),
                    creation_date: "-".to_string(),
                });
            }
        }
    }

    Ok(all_buckets)
}

// ── S3 グローバル検索 ──────────────────────────────────────────────────────────

/// バケット名・オブジェクトキーを横断検索した結果の1件
pub struct S3SearchResult {
    pub bucket: String,
    pub profile: String,
    pub key: String, // オブジェクトキー
    pub size: String,
    pub last_modified: String,
}

enum S3SearchMsg {
    Append(Vec<S3SearchResult>),
    Done,
    Error(String),
}

pub struct S3GlobalSearch {
    pub results: Vec<S3SearchResult>,
    pub loading: bool,
    pub error: Option<String>,
    started: bool,
    tx: Sender<S3SearchMsg>,
    rx: Receiver<S3SearchMsg>,
}

impl S3GlobalSearch {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { results: Vec::new(), loading: false, error: None, started: false, tx, rx }
    }

    pub fn is_started(&self) -> bool { self.started }

    /// (profile, bucket_name) のリストを受け取り、全オブジェクトを並行取得
    pub fn start(&mut self, buckets: Vec<(String, String)>) {
        self.loading = true;
        self.error = None;
        self.results.clear();
        self.started = true;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(search_all_s3_objects(buckets, tx.clone())));
            if let Err(e) = result {
                tx.send(S3SearchMsg::Error(e)).ok();
            }
        });
    }

    pub fn reset(&mut self) {
        self.results.clear();
        self.loading = false;
        self.error = None;
        self.started = false;
    }

    pub fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                S3SearchMsg::Append(items) => { self.results.extend(items); }
                S3SearchMsg::Done         => { self.loading = false; }
                S3SearchMsg::Error(e)     => { self.error = Some(e); self.loading = false; }
            }
        }
    }
}

async fn search_all_s3_objects(
    buckets: Vec<(String, String)>,
    tx: Sender<S3SearchMsg>,
) -> Result<(), String> {
    use aws_config::meta::region::RegionProviderChain;
    use aws_config::Region;

    for (profile, bucket_name) in &buckets {
        // バケットリージョンを取得
        let rp = RegionProviderChain::default_provider().or_else("us-east-1");
        let cfg = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .profile_name(profile.as_str()).region(rp).load().await;
        let s3 = aws_sdk_s3::Client::new(&cfg);

        let bucket_region = match s3.get_bucket_location().bucket(bucket_name).send().await {
            Ok(loc) => {
                let c = loc.location_constraint().map(|c| c.as_str()).unwrap_or("");
                if c.is_empty() { "us-east-1".to_string() } else { c.to_string() }
            }
            Err(_) => continue,
        };

        let cfg = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .profile_name(profile.as_str())
            .region(Region::new(bucket_region))
            .load().await;
        let s3 = aws_sdk_s3::Client::new(&cfg);

        let mut continuation: Option<String> = None;
        let mut total = 0usize;

        loop {
            let mut req = s3.list_objects_v2().bucket(bucket_name).max_keys(1000_i32);
            if let Some(ref token) = continuation {
                req = req.continuation_token(token);
            }
            match req.send().await {
                Ok(resp) => {
                    let items: Vec<S3SearchResult> = resp.contents().iter().map(|obj| {
                        S3SearchResult {
                            bucket: bucket_name.clone(),
                            profile: profile.clone(),
                            key: obj.key().unwrap_or("-").to_string(),
                            size: format_size(obj.size().unwrap_or(0)),
                            last_modified: obj.last_modified()
                                .map(|d| d.fmt(aws_sdk_s3::primitives::DateTimeFormat::DateTime)
                                          .unwrap_or_else(|_| "-".to_string()))
                                .unwrap_or_else(|| "-".to_string()),
                        }
                    }).collect();
                    total += items.len();
                    tx.send(S3SearchMsg::Append(items)).ok();
                    if resp.is_truncated().unwrap_or(false) && total < 10_000 {
                        continuation = resp.next_continuation_token().map(|s| s.to_string());
                    } else {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }

    tx.send(S3SearchMsg::Done).ok();
    Ok(())
}
