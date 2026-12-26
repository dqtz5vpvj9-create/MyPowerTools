//! Strict, bounded XML parser for WebDAV `DAV:multistatus` responses.
//!
//! Handles arbitrary namespace prefixes bound to `"DAV:"`, default namespaces, XML entities
//! (including decimal and hex numeric character references), CDATA sections, comments, and
//! processing instructions without external XML dependencies.

use anyhow::{Result, bail};

const DAV_NS: &str = "DAV:";
const MAX_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DavResponseEntry {
    pub href: String,
    pub getlastmodified: Option<String>,
    pub getcontentlength: Option<u64>,
    pub is_collection: bool,
}

pub fn parse_multistatus(xml: &str) -> Result<Vec<DavResponseEntry>> {
    if xml.len() > MAX_XML_BYTES {
        bail!("WebDAV XML 响应超过大小上限。");
    }
    let mut parser = Parser {
        input: xml,
        pos: 0,
        ns_stack: Vec::new(),
        entries: Vec::new(),
        current: None,
        in_href: false,
        in_last_modified: false,
        in_content_length: false,
        in_resource_type: false,
        text_buf: String::new(),
    };
    parser.parse()?;
    Ok(parser.entries)
}

struct Frame {
    local: String,
    is_dav: bool,
    bindings: Vec<(Option<String>, String)>,
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    ns_stack: Vec<Frame>,
    entries: Vec<DavResponseEntry>,
    current: Option<DavResponseEntry>,
    in_href: bool,
    in_last_modified: bool,
    in_content_length: bool,
    in_resource_type: bool,
    text_buf: String,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn parse(&mut self) -> Result<()> {
        while let Some(lt_rel) = self.rest().find('<') {
            if lt_rel > 0 {
                let text = &self.rest()[..lt_rel];
                if self.in_href || self.in_last_modified || self.in_content_length {
                    self.text_buf.push_str(&decode_entities(text)?);
                }
                self.pos += lt_rel;
            }
            let r = self.rest();
            if r.starts_with("<!--") {
                let end = r[4..]
                    .find("-->")
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML 注释未闭合。"))?;
                self.pos += 4 + end + 3;
            } else if r.starts_with("<?") {
                let end = r[2..]
                    .find("?>")
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML 处理指令未闭合。"))?;
                self.pos += 2 + end + 2;
            } else if r.starts_with("<![CDATA[") {
                let end = r[9..]
                    .find("]]>")
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML CDATA 未闭合。"))?;
                if self.in_href || self.in_last_modified || self.in_content_length {
                    self.text_buf.push_str(&r[9..9 + end]);
                }
                self.pos += 9 + end + 3;
            } else if r.starts_with("<!") {
                let end = r[2..]
                    .find('>')
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML 声明未闭合。"))?;
                self.pos += 2 + end + 1;
            } else if r.starts_with("</") {
                self.parse_end_tag()?;
            } else {
                self.parse_start_tag()?;
            }
        }
        Ok(())
    }

    fn parse_start_tag(&mut self) -> Result<()> {
        self.pos += 1; // skip '<'
        let name = self.read_name()?;
        let mut attrs = Vec::new();
        let mut self_closing = false;
        loop {
            self.skip_ws();
            let r = self.rest();
            if r.is_empty() {
                bail!("WebDAV XML 标签未闭合。");
            }
            if r.starts_with("/>") {
                self.pos += 2;
                self_closing = true;
                break;
            }
            if r.starts_with('>') {
                self.pos += 1;
                break;
            }
            let attr_name = self.read_name()?;
            self.skip_ws();
            if !self.rest().starts_with('=') {
                bail!("WebDAV XML 属性缺少 '='。");
            }
            self.pos += 1;
            self.skip_ws();
            let attr_val = self.read_attr_value()?;
            attrs.push((attr_name, attr_val));
        }

        if self.ns_stack.len() >= MAX_DEPTH {
            bail!("WebDAV XML 嵌套深度超过上限。");
        }
        let mut bindings = Vec::new();
        for (k, v) in attrs {
            if k == "xmlns" {
                bindings.push((None, decode_entities(&v)?));
            } else if let Some(prefix) = k.strip_prefix("xmlns:") {
                bindings.push((Some(prefix.to_string()), decode_entities(&v)?));
            }
        }
        let (prefix, local) = split_qname(&name);
        let ns = self.resolve_ns(prefix, &bindings);
        let is_dav = ns.as_deref() == Some(DAV_NS);
        let frame = Frame {
            local: local.to_string(),
            is_dav,
            bindings,
        };
        self.on_start(&frame);
        self.ns_stack.push(frame);
        if self_closing {
            self.pop_frame();
        }
        Ok(())
    }

    fn parse_end_tag(&mut self) -> Result<()> {
        self.pos += 2; // skip "</"
        let _name = self.read_name()?;
        self.skip_ws();
        if !self.rest().starts_with('>') {
            bail!("WebDAV XML 结束标签格式无效。");
        }
        self.pos += 1;
        if self.ns_stack.is_empty() {
            bail!("WebDAV XML 结束标签不匹配。");
        }
        self.pop_frame();
        Ok(())
    }

    fn on_start(&mut self, frame: &Frame) {
        if !frame.is_dav {
            return;
        }
        match frame.local.as_str() {
            "response" => {
                self.current = Some(DavResponseEntry::default());
            }
            "href" if self.current.is_some() => {
                self.in_href = true;
                self.text_buf.clear();
            }
            "getlastmodified" if self.current.is_some() => {
                self.in_last_modified = true;
                self.text_buf.clear();
            }
            "getcontentlength" if self.current.is_some() => {
                self.in_content_length = true;
                self.text_buf.clear();
            }
            "resourcetype" if self.current.is_some() => {
                self.in_resource_type = true;
            }
            "collection" if self.in_resource_type => {
                if let Some(entry) = self.current.as_mut() {
                    entry.is_collection = true;
                }
            }
            _ => {}
        }
    }

    fn pop_frame(&mut self) {
        let Some(frame) = self.ns_stack.pop() else {
            return;
        };
        if !frame.is_dav {
            return;
        }
        match frame.local.as_str() {
            "href" if self.in_href => {
                self.in_href = false;
                if let Some(entry) = self.current.as_mut() {
                    entry.href = self.text_buf.trim().to_string();
                }
                self.text_buf.clear();
            }
            "getlastmodified" if self.in_last_modified => {
                self.in_last_modified = false;
                if let Some(entry) = self.current.as_mut() {
                    let val = self.text_buf.trim();
                    if !val.is_empty() {
                        entry.getlastmodified = Some(val.to_string());
                    }
                }
                self.text_buf.clear();
            }
            "getcontentlength" if self.in_content_length => {
                self.in_content_length = false;
                if let Some(entry) = self.current.as_mut() {
                    if let Ok(len) = self.text_buf.trim().parse::<u64>() {
                        entry.getcontentlength = Some(len);
                    }
                }
                self.text_buf.clear();
            }
            "resourcetype" => {
                self.in_resource_type = false;
            }
            "response" => {
                if let Some(entry) = self.current.take() {
                    if !entry.href.is_empty() {
                        self.entries.push(entry);
                    }
                }
            }
            _ => {}
        }
    }

    fn resolve_ns(
        &self,
        prefix: Option<&str>,
        current_bindings: &[(Option<String>, String)],
    ) -> Option<String> {
        for (k, v) in current_bindings.iter().rev() {
            if k.as_deref() == prefix {
                return Some(v.clone());
            }
        }
        for frame in self.ns_stack.iter().rev() {
            for (k, v) in frame.bindings.iter().rev() {
                if k.as_deref() == prefix {
                    return Some(v.clone());
                }
            }
        }
        None
    }

    fn skip_ws(&mut self) {
        let len = self
            .rest()
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        self.pos += len;
    }

    fn read_name(&mut self) -> Result<String> {
        let len = self
            .rest()
            .char_indices()
            .take_while(|(_, c)| {
                !c.is_whitespace() && !matches!(c, '>' | '/' | '=' | '"' | '\'' | '<')
            })
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        if len == 0 {
            bail!("WebDAV XML 名称为空。");
        }
        let name = self.rest()[..len].to_string();
        self.pos += len;
        Ok(name)
    }

    fn read_attr_value(&mut self) -> Result<String> {
        let r = self.rest();
        let quote = r
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'')
            .ok_or_else(|| anyhow::anyhow!("WebDAV XML 属性值缺少引号。"))?;
        self.pos += 1;
        let end = self
            .rest()
            .find(quote)
            .ok_or_else(|| anyhow::anyhow!("WebDAV XML 属性值未闭合。"))?;
        let val = self.rest()[..end].to_string();
        self.pos += end + 1;
        Ok(val)
    }
}

fn split_qname(name: &str) -> (Option<&str>, &str) {
    match name.split_once(':') {
        Some((p, l)) => (Some(p), l),
        None => (None, name),
    }
}

fn decode_entities(input: &str) -> Result<String> {
    if !input.contains('&') {
        return Ok(input.to_string());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after
            .find(';')
            .ok_or_else(|| anyhow::anyhow!("WebDAV XML 实体未闭合。"))?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => {
                let code = u32::from_str_radix(&e[2..], 16)
                    .map_err(|_| anyhow::anyhow!("WebDAV XML 十六进制实体无效。"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML 字符编码无效。"))?;
                out.push(ch);
            }
            e if e.starts_with('#') => {
                let code = e[1..]
                    .parse::<u32>()
                    .map_err(|_| anyhow::anyhow!("WebDAV XML 数字实体无效。"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| anyhow::anyhow!("WebDAV XML 字符编码无效。"))?;
                out.push(ch);
            }
            _ => bail!("WebDAV XML 包含未知实体：&{entity};"),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}
