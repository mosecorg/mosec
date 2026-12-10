use logforth::diagnostic::Diagnostic;
use logforth::kv::{KeyView, ValueView, Visitor};
use logforth::record::Record;
use logforth_core::error::Error;
use serde::Serialize;
use serde_json::Map;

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
