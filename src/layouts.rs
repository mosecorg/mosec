use logforth::diagnostic::Diagnostic;
use logforth::kv::{KeyView, ValueView, Visitor};
use logforth::layout::text::anstyle::{AnsiColor, Color, Style};
use logforth::layout::text::color;
use logforth::record::{Level, Record};
use logforth_core::error::Error;
use serde::Serialize;
use serde_json::Map;

#[derive(Debug)]
pub(crate) struct ColoredLayout;

impl logforth::layout::Layout for ColoredLayout {
    fn format(
        &self,
        record: &Record,
        diags: &dyn Diagnostic,
        buf: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let ts = jiff::Timestamp::try_from(record.time()).unwrap();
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
        let message = record.payload();

        struct KvWriter(String);

        impl Visitor for KvWriter {
            fn visit(&mut self, key: KeyView, value: ValueView) -> Result<(), Error> {
                use std::fmt::Write;
                match value {
                    ValueView::BorrowedStr(value) | ValueView::StaticStr(value) => {
                        write!(&mut self.0, " {key}={value:?}").unwrap()
                    }
                    ValueView::Debug(_) => {
                        write!(&mut self.0, " {key}={:?}", value.to_string()).unwrap()
                    }
                    _ => write!(&mut self.0, " {key}={value}").unwrap(),
                }
                Ok(())
            }
        }

        let level = record.level().name();
        let mut visitor = KvWriter(format!(
            "{ts:.6} {style}{level:>6}{style:#} {target}:{line} {message}"
        ));
        record.key_values().visit(&mut visitor)?;
        diags.visit(&mut visitor)?;

        buf.extend_from_slice(visitor.0.as_bytes());
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct JsonLayout;

impl logforth::layout::Layout for JsonLayout {
    fn format(
        &self,
        record: &Record,
        diags: &dyn Diagnostic,
        buf: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let ts = jiff::Timestamp::try_from(record.time()).unwrap();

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
        visitor
            .0
            .insert("message".to_string(), record.payload().to_string().into());
        record.key_values().visit(&mut visitor)?;
        diags.visit(&mut visitor)?;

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
