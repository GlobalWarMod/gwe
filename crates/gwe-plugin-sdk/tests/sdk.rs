use gwe_plugin_sdk::abi::{GweValue, PLUGIN_API_VERSION};
use gwe_plugin_sdk::{
    Error, EventReply, EventView, InitCtx, Plugin, PluginResult, SaveReader, SaveWriter, SimCtx,
    UnloadCtx,
};

struct DummyPlugin {
    logged: u32,
}

impl Plugin for DummyPlugin {
    fn on_init(&mut self, ctx: &mut InitCtx) -> Result<(), Error> {
        ctx.log(2, format!("init {}", ctx.addon_id()));
        self.logged += 1;
        Ok(())
    }

    fn on_unload(&mut self, ctx: &mut UnloadCtx) {
        assert!(!ctx.addon_id().is_empty());
    }

    fn on_sim_start(&mut self, ctx: &mut SimCtx) {
        assert_eq!(ctx.tick(), 0);
    }

    fn on_save(&mut self, writer: &mut SaveWriter) -> Result<(), Error> {
        writer.write("state", b"abc")?;
        Ok(())
    }

    fn on_load(&mut self, reader: &mut SaveReader) -> Result<(), Error> {
        assert_eq!(reader.read("state"), Some(&b"abc"[..]));
        Ok(())
    }

    fn on_event(&mut self, event: &EventView<'_>) -> Result<EventReply, Error> {
        if event.name() == "stop.event" {
            return Ok(EventReply::Cancel);
        }
        Ok(EventReply::Continue)
    }
}

#[test]
fn plugin_trait_defaults_and_overrides() {
    struct Minimal;
    impl Plugin for Minimal {}

    let mut plugin = Minimal;
    let mut init = InitCtx::new("demo_addon");
    assert!(plugin.on_init(&mut init).is_ok());
    plugin.on_unload(&mut UnloadCtx::new("demo_addon"));
    plugin.on_sim_start(&mut SimCtx::new("demo_addon", 0));
    let mut writer = SaveWriter::new();
    assert!(plugin.on_save(&mut writer).is_ok());
    assert!(writer.blocks().is_empty());
    let mut reader = SaveReader::default();
    assert!(plugin.on_load(&mut reader).is_ok());
    let args: [GweValue; 0] = [];
    let view = EventView::new("engine.tick", &args);
    assert_eq!(plugin.on_event(&view).unwrap(), EventReply::Continue);

    let mut dummy = DummyPlugin { logged: 0 };
    let mut init = InitCtx::new("demo_addon");
    dummy.on_init(&mut init).unwrap();
    assert_eq!(dummy.logged, 1);
    assert_eq!(init.logs().len(), 1);
    assert_eq!(init.logs()[0].message, "init demo_addon");
    assert_eq!(init.logs()[0].level, 2);
    dummy.on_unload(&mut UnloadCtx::new("demo_addon"));
    dummy.on_sim_start(&mut SimCtx::new("demo_addon", 0));

    let mut writer = SaveWriter::new();
    dummy.on_save(&mut writer).unwrap();
    let blocks = writer.into_blocks();
    let mut reader = SaveReader::new(blocks);
    dummy.on_load(&mut reader).unwrap();

    let args = [GweValue::int(1)];
    let view = EventView::new("stop.event", &args);
    assert_eq!(dummy.on_event(&view).unwrap(), EventReply::Cancel);
    let view = EventView::new("other.event", &args);
    assert_eq!(dummy.on_event(&view).unwrap(), EventReply::Continue);
    let _: &dyn Plugin = &dummy;
    let _boxed: Box<dyn Plugin> = Box::new(Minimal);
}

#[test]
fn init_ctx_accessors_and_logging() {
    let mut ctx = InitCtx::new("my_addon");
    assert_eq!(ctx.addon_id(), "my_addon");
    assert_eq!(ctx.addon_id().len(), 8);
    assert_eq!(ctx.api_version(), PLUGIN_API_VERSION);
    assert!(ctx.logs().is_empty());
    ctx.log(0, "error line");
    ctx.log(2, String::from("info line"));
    assert_eq!(ctx.logs().len(), 2);
    assert_eq!(ctx.logs()[0].level, 0);
    assert_eq!(ctx.logs()[0].message, "error line");
    assert_eq!(ctx.logs()[1].message, "info line");
    let cloned = ctx.clone();
    assert_eq!(cloned.logs().len(), 2);
}

#[test]
fn sim_and_unload_contexts() {
    let ctx = SimCtx::new("demo", 42);
    assert_eq!(ctx.addon_id(), "demo");
    assert_eq!(ctx.tick(), 42);
    let unload = UnloadCtx::new("demo");
    assert_eq!(unload.addon_id(), "demo");
}

#[test]
fn save_writer_and_reader_roundtrip() {
    let mut writer = SaveWriter::new();
    writer.write("state", b"hello").unwrap();
    writer.write("timers", &[1, 2, 3]).unwrap();
    assert_eq!(writer.blocks().len(), 2);
    // Duplicate and empty names are rejected without changing the blocks.
    let err = writer.write("state", b"again").unwrap_err();
    assert_eq!(err.code(), gwe_plugin_sdk::abi::GWE_ERROR_INVALID_ARGUMENT);
    assert!(err.message().contains("duplicate"));
    let err = writer.write("", b"x").unwrap_err();
    assert!(err.message().contains("empty"));
    assert_eq!(writer.blocks().len(), 2);

    let reader = SaveReader::new(writer.into_blocks());
    assert_eq!(reader.len(), 2);
    assert!(!reader.is_empty());
    assert_eq!(reader.read("state"), Some(&b"hello"[..]));
    assert_eq!(reader.read("timers"), Some(&[1u8, 2, 3][..]));
    assert_eq!(reader.read("missing"), None);
    assert_eq!(reader.names(), vec!["state", "timers"]);
    let empty = SaveReader::default();
    assert!(empty.is_empty());
    assert_eq!(empty.read("state"), None);
}

#[test]
fn event_view_accessors() {
    let args = [GweValue::int(1), GweValue::int(2)];
    let view = EventView::new("actor.on_hit", &args);
    assert_eq!(view.name(), "actor.on_hit");
    assert_eq!(view.argc(), 2);
    assert_eq!(view.args().len(), 2);
    assert_eq!(view.args()[0].r#type, gwe_plugin_sdk::abi::GWE_VALUE_INT);
    let empty = EventView::new("x.y", &[]);
    assert_eq!(empty.argc(), 0);
}

#[test]
fn error_type_display_and_conversions() {
    let err = Error::new(-4, "bad argument");
    assert_eq!(err.code(), -4);
    assert_eq!(err.message(), "bad argument");
    assert_eq!(err.to_string(), "[-4] bad argument");
    let from_str: Error = "plain failure".into();
    assert_eq!(from_str.code(), gwe_plugin_sdk::abi::GWE_ERROR);
    let from_string: Error = String::from("owned").into();
    assert_eq!(from_string.message(), "owned");
    let boxed: Box<dyn std::error::Error> = Box::new(err);
    assert!(boxed.to_string().contains("bad argument"));
    fn returns_result() -> PluginResult<i32> {
        Err(Error::new(gwe_plugin_sdk::abi::GWE_ERROR_UNTRUSTED, "no"))
    }
    let result = returns_result();
    assert_eq!(result.unwrap_err().code(), gwe_plugin_sdk::abi::GWE_ERROR_UNTRUSTED);
}
