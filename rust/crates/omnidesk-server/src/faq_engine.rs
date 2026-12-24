//! Port of packages/faq-engine (safe Handlebars + helpers + theme compile/render).
//!
//! Value-returning helpers implement `HelperDef::call_inner` so subexpressions
//! (`{{#if (len ...)}}`, `{{#if (eq ...)}}`, ...) get typed JSON values (bool/number)
//! instead of strings, matching Handlebars.js semantics.

use crate::faq_portal_config::{sanitize_custom_css, sanitize_hex_color, sanitize_http_url};
use crate::util::{js_encode_uri_component, js_nil_to_string};
use chrono::{DateTime, SecondsFormat, Utc};
use handlebars::{
    Context, Handlebars, Helper, HelperDef, HelperResult, Output, RenderContext, RenderError, RenderErrorReason,
    Renderable, ScopedJson,
};
use serde_json::{json, Value};

pub struct CompiledThemeBundle {
    pub theme_key: String,
    pub hbs: Handlebars<'static>,
    pub pages: Vec<String>,
}

fn js_num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn root_of(ctx: &Context) -> &Value {
    ctx.data()
}

fn path_of(root: &Value, key: &str, default: &str) -> String {
    root.get("paths")
        .and_then(|p| p.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

fn build_url_helper(base_path: &str, suffix: &str) -> String {
    let clean_base = base_path.trim_end_matches('/');
    let clean_suffix = if suffix.starts_with('/') {
        suffix.to_string()
    } else {
        format!("/{suffix}")
    };
    if clean_base.is_empty() {
        return clean_suffix;
    }
    if clean_suffix == "/" {
        return clean_base.to_string();
    }
    format!("{clean_base}{clean_suffix}")
}

fn html_escape_js(data: &str) -> String {
    let mut out = String::with_capacity(data.len());
    for ch in data.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            '`' => out.push_str("&#x60;"),
            '=' => out.push_str("&#x3D;"),
            c => out.push(c),
        }
    }
    out
}

#[derive(Clone, Copy)]
enum H {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    And,
    Or,
    Not,
    Len,
    Urlencode,
    Join,
    Excerpt,
    FormatDate,
    SafeUrl,
    SafeColor,
    AssetUrl,
    HomeUrl,
    ListUrl,
    SitemapUrl,
    DetailUrl,
    CategoryUrl,
    TagUrl,
}

impl HelperDef for H {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        _: &'reg Handlebars<'reg>,
        ctx: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
    ) -> Result<ScopedJson<'rc>, RenderError> {
        let pv = |i: usize| h.param(i).map(|p| p.value().clone()).unwrap_or(Value::Null);
        let val: Value = match self {
            H::Eq => json!(pv(0) == pv(1)),
            H::Ne => json!(pv(0) != pv(1)),
            H::Gt => json!(js_num(&pv(0)) > js_num(&pv(1))),
            H::Gte => json!(js_num(&pv(0)) >= js_num(&pv(1))),
            H::Lt => json!(js_num(&pv(0)) < js_num(&pv(1))),
            H::And => json!(h.params().iter().all(|p| truthy(p.value()))),
            H::Or => json!(h.params().iter().any(|p| truthy(p.value()))),
            H::Not => json!(!truthy(&pv(0))),
            H::Len => {
                let n = match pv(0) {
                    Value::Array(a) => a.len() as i64,
                    Value::String(s) => s.encode_utf16().count() as i64,
                    _ => 0,
                };
                json!(n)
            }
            H::Urlencode => json!(js_encode_uri_component(&js_nil_to_string(Some(&pv(0))))),
            H::Join => {
                let sep = match pv(1) {
                    Value::String(s) => s,
                    _ => ", ".to_string(),
                };
                let out = match pv(0) {
                    Value::Array(arr) => arr
                        .iter()
                        .map(|x| js_nil_to_string(Some(x)))
                        .collect::<Vec<_>>()
                        .join(&sep),
                    _ => String::new(),
                };
                json!(out)
            }
            H::Excerpt => {
                let s = js_nil_to_string(Some(&pv(0))).trim().to_string();
                let n = match pv(1) {
                    Value::Number(num) => num.as_f64().filter(|f| *f > 10.0).map(|f| f as usize).unwrap_or(120),
                    _ => 120,
                };
                if s.encode_utf16().count() > n {
                    json!(format!("{}…", crate::util::js_slice(&s, n)))
                } else {
                    json!(s)
                }
            }
            H::FormatDate => {
                let raw = js_nil_to_string(Some(&pv(0))).trim().to_string();
                let res = if raw.is_empty() {
                    String::new()
                } else {
                    match DateTime::parse_from_rfc3339(&raw) {
                        Ok(dt) => {
                            let iso = dt.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true);
                            iso[..10.min(iso.len())].to_string()
                        }
                        Err(_) => crate::util::js_slice(&raw, 10),
                    }
                };
                json!(res)
            }
            H::SafeUrl => {
                let s = sanitize_http_url(&js_nil_to_string(Some(&pv(0))));
                json!(if s.is_empty() { "#".to_string() } else { s })
            }
            H::SafeColor => {
                json!(sanitize_hex_color(&js_nil_to_string(Some(&pv(0))), "#0F62FE"))
            }
            H::AssetUrl => {
                let root = root_of(ctx);
                let asset_base = path_of(root, "assetBase", "/faq-assets/default")
                    .trim_end_matches('/')
                    .to_string();
                let ver = root
                    .get("paths")
                    .and_then(|p| p.get("assetVersion"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("1")
                    .to_string();
                let clean_file = js_nil_to_string(Some(&pv(0))).trim_start_matches('/').to_string();
                json!(format!(
                    "{asset_base}/{clean_file}?v={}",
                    js_encode_uri_component(&ver)
                ))
            }
            H::HomeUrl => json!(path_of(root_of(ctx), "home", "/")),
            H::ListUrl => json!(path_of(root_of(ctx), "list", "/list")),
            H::SitemapUrl => json!(path_of(root_of(ctx), "sitemap", "/sitemap.xml")),
            H::DetailUrl | H::CategoryUrl | H::TagUrl => {
                let root = root_of(ctx);
                let base_path = root
                    .get("paths")
                    .and_then(|p| p.get("basePath"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let prefix = match self {
                    H::DetailUrl => "/p/",
                    H::CategoryUrl => "/category/",
                    _ => "/tag/",
                };
                let arg = js_nil_to_string(Some(&pv(0)));
                json!(build_url_helper(&base_path, &format!("{prefix}{}", js_encode_uri_component(&arg))))
            }
        };
        Ok(ScopedJson::Derived(val))
    }
}

struct JsonLdHelper;

impl HelperDef for JsonLdHelper {
    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        _: &'reg Handlebars<'reg>,
        _: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
    ) -> Result<ScopedJson<'rc>, RenderError> {
        let out = match h.param(0).map(|p| p.value()) {
            Some(v) if truthy(v) => {
                let json = serde_json::to_string(v)
                    .unwrap_or_else(|_| "null".to_string())
                    .replace('<', "\\u003c");
                format!("<script type=\"application/ld+json\">{json}</script>")
            }
            _ => String::new(),
        };
        Ok(ScopedJson::Derived(json!(out)))
    }

    fn call<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        ctx: &'rc Context,
        rc: &mut RenderContext<'reg, 'rc>,
        out: &mut dyn Output,
    ) -> HelperResult {
        let v = self.call_inner(h, r, ctx, rc)?;
        out.write(&v.render())?;
        Ok(())
    }
}

pub fn create_safe_handlebars() -> Handlebars<'static> {
    let mut hbs = Handlebars::new();
    hbs.register_escape_fn(html_escape_js);
    for (name, helper) in [
        ("eq", H::Eq),
        ("ne", H::Ne),
        ("gt", H::Gt),
        ("gte", H::Gte),
        ("lt", H::Lt),
        ("and", H::And),
        ("or", H::Or),
        ("not", H::Not),
        ("len", H::Len),
        ("urlencode", H::Urlencode),
        ("join", H::Join),
        ("excerpt", H::Excerpt),
        ("formatDate", H::FormatDate),
        ("safeUrl", H::SafeUrl),
        ("safeColor", H::SafeColor),
        ("assetUrl", H::AssetUrl),
        ("homeUrl", H::HomeUrl),
        ("listUrl", H::ListUrl),
        ("sitemapUrl", H::SitemapUrl),
        ("detailUrl", H::DetailUrl),
        ("categoryUrl", H::CategoryUrl),
        ("tagUrl", H::TagUrl),
    ] {
        hbs.register_helper(name, Box::new(helper));
    }
    hbs.register_helper("jsonLd", Box::new(JsonLdHelper));
    hbs
}


/// Mirrors a Handlebars.js whitespace quirk: inside an `{{#if}}...{{else if}}...{{/if}}`
/// chain, the newline immediately after the final closing `{{/if}}` is omitted.
fn js_else_if_newline_fix(src: &str) -> String {
    if !src.contains("{{else if") {
        return src.to_string();
    }
    let mut out = src.to_string();
    let mut search_from = 0usize;
    while let Some(rel) = out[search_from..].find("{{else if") {
        let start = search_from + rel;
        if let Some(close_rel) = out[start..].find("{{/if}}") {
            let close_end = start + close_rel + "{{/if}}".len();
            if out[close_end..].starts_with('\n') {
                out.remove(close_end);
            }
            search_from = start + "{{else if".len();
        } else {
            break;
        }
    }
    out
}

pub fn compile_theme_from_dir(theme_dir: &std::path::Path) -> Result<CompiledThemeBundle, String> {
    let manifest_path = theme_dir.join("theme.json");
    if !manifest_path.exists() {
        return Err(format!("主题目录缺少 theme.json: {}", theme_dir.display()));
    }
    let manifest_val: Value = std::fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let theme_key = manifest_val
        .get("themeKey")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    let mut hbs = create_safe_handlebars();

    let partials_dir = theme_dir.join("partials");
    if partials_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&partials_dir) {
            let mut names: Vec<String> = Vec::new();
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".hbs") {
                        names.push(name.to_string());
                    }
                }
            }
            names.sort();
            for name in names {
                if let Ok(content) = std::fs::read_to_string(partials_dir.join(&name)) {
                    let partial_name = &name[..name.len() - 4];
                    hbs.register_partial(partial_name, js_else_if_newline_fix(&content))
                        .map_err(|e| format!("register partial {partial_name}: {e}"))?;
                }
            }
        }
    }

    let mut pages: Vec<String> = Vec::new();
    for page in ["home", "list", "detail", "unavailable", "layout"] {
        let file = theme_dir.join(format!("{page}.hbs"));
        if !file.exists() {
            return Err(format!("主题缺少必需模板文件: {page}.hbs"));
        }
        let src = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
        hbs.register_template_string(page, js_else_if_newline_fix(&src))
            .map_err(|e| format!("compile {page}.hbs: {e}"))?;
        if page != "layout" {
            pages.push(page.to_string());
        }
    }

    Ok(CompiledThemeBundle {
        theme_key,
        hbs,
        pages,
    })
}

pub fn render_theme_page(bundle: &CompiledThemeBundle, context: &Value) -> Result<String, String> {
    let mut safe_ctx = context.clone();
    if let Some(obj) = safe_ctx.as_object_mut() {
        let custom_css = obj
            .get("customCss")
            .and_then(|v| v.as_str())
            .map(sanitize_custom_css)
            .unwrap_or_default();
        obj.insert("customCss".into(), json!(custom_css));
        if let Some(site) = obj.get_mut("site").and_then(|v| v.as_object_mut()) {
            let theme_color = site
                .get("themeColor")
                .and_then(|v| v.as_str())
                .unwrap_or("#0F62FE");
            site.insert("themeColor".into(), json!(sanitize_hex_color(theme_color, "#0F62FE")));
        }
    }
    let page_type = safe_ctx
        .get("pageType")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !bundle.pages.iter().any(|p| p == &page_type) {
        return Err(format!("Unsupported FAQ portal page type: {page_type}"));
    }
    let body = bundle
        .hbs
        .render(&page_type, &safe_ctx)
        .map_err(|e| e.to_string())?;
    let mut layout_ctx = safe_ctx.clone();
    if let Some(obj) = layout_ctx.as_object_mut() {
        obj.insert("body".into(), json!(body));
    }
    bundle.hbs.render("layout", &layout_ctx).map_err(|e| e.to_string())
}

#[allow(dead_code)]
fn _keep(e: RenderError) -> RenderError {
    RenderError::from(RenderErrorReason::Other(format!("{e:?}")))
}
