use std::io::Write;

use logforth::context::Context;
use logforth::error::Error;
use logforth::kv::{KeyView, ValueView, Visitor};
use logforth::layout::text::anstyle::{AnsiColor, Color, Style};
use logforth::layout::text::color;
use logforth::record::{Level, Record};
use serde::Serialize;
use serde_json::Map;

#[derive(Debug)]
pub(crate) struct ColoredLayout;

impl logforth::layout::Layout for ColoredLayout {
    fn format(&self, record: &Record, ctx: &dyn Context, buf: &mut Vec<u8>) -> Result<(), Error> {
        let ts = jiff::Timestamp::try_from(record.time())
            .map_err(|err| Error::new("invalid record timestamp").with_source(err))?;
        let color = match record.level() {
            Level::Fatal | Level::Fatal2 | Level::Fatal3 | Level::Fatal4 => AnsiColor::BrightRed,
            Level::Error | Level::Error2 | Level::Error3 | Level::Error4 => AnsiColor::Red,
            Level::Warn | Level::Warn2 | Level::Warn3 | Level::Warn4 => AnsiColor::Yellow,
            Level::Info | Level::Info2 | Level::Info3 | Level::Info4 => AnsiColor::Green,
            Level::Debug | Level::Debug2 | Level::Debug3 | Level::Debug4 => AnsiColor::Blue,
            Level::Trace | Level::Trace2 | Level::Trace3 | Level::Trace4 => AnsiColor::Magenta,
        };
        let style = if color::stderr() {
            Style::new().fg_color(Some(Color::Ansi(color)))
        } else {
            Style::new()
        };
        let target = record.module_path().unwrap_or_default();
        let line = record.line().unwrap_or_default();
        let level = record.level().name();

        fn format_error(err: std::io::Error) -> Error {
            Error::new("failed to format log record").with_source(err)
        }

        write!(buf, "{ts:.6} {style}{level:>6}{style:#} {target}:{line}").map_err(format_error)?;
        if let Some(message) = record.message() {
            write!(buf, " {message}").map_err(format_error)?;
        }

        struct KvWriter<'a>(&'a mut Vec<u8>);

        impl Visitor for KvWriter<'_> {
            fn visit(&mut self, key: KeyView, value: ValueView) -> Result<(), Error> {
                match value {
                    ValueView::BorrowedStr(value) | ValueView::StaticStr(value) => {
                        write!(self.0, " {key}={value:?}")
                    }
                    ValueView::Debug(_) => write!(self.0, " {key}={:?}", value.to_string()),
                    _ => write!(self.0, " {key}={value}"),
                }
                .map_err(format_error)
            }
        }

        let mut visitor = KvWriter(buf);
        record.key_values().visit(&mut visitor)?;
        ctx.visit(&mut visitor)?;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct JsonLayout;

impl logforth::layout::Layout for JsonLayout {
    fn format(&self, record: &Record, ctx: &dyn Context, buf: &mut Vec<u8>) -> Result<(), Error> {
        let ts = jiff::Timestamp::try_from(record.time())
            .map_err(|err| Error::new("invalid record timestamp").with_source(err))?;

        struct FieldsVisitor(Map<String, serde_json::Value>);

        impl Visitor for FieldsVisitor {
            fn visit(&mut self, key: KeyView, value: ValueView) -> Result<(), Error> {
                let key = key.to_string();
                match serde_json::to_value(value) {
                    Ok(value) => self.0.insert(key, value),
                    Err(_) => self.0.insert(key, value.to_string().into()),
                };
                Ok(())
            }
        }

        let mut visitor = FieldsVisitor(Map::new());
        if let Some(message) = record.message() {
            visitor
                .0
                .insert("message".to_string(), message.to_string().into());
        }
        record.key_values().visit(&mut visitor)?;
        ctx.visit(&mut visitor)?;

        #[derive(Debug, Clone, Serialize)]
        struct RecordLine<'a> {
            timestamp: String,
            level: &'a str,
            target: String,
            #[serde(skip_serializing_if = "Map::is_empty")]
            fields: Map<String, serde_json::Value>,
        }

        let record_line = RecordLine {
            timestamp: format!("{ts:.6}"),
            level: record.level().name(),
            target: format!(
                "{}:{}",
                record.module_path().unwrap_or_default(),
                record.line().unwrap_or_default(),
            ),
            fields: visitor.0,
        };

        serde_json::to_writer(buf, &record_line)
            .map_err(|err| Error::new("failed to serialize log record").with_source(err))
    }
}
