//! One-shot campaign effects. Only the frame thread touches renderer pools.
use gwe_lua_api::{LuaApi, ScriptValue};
use gwe_render::{ImpactFx, ImpactKind, MuzzleFlash, Renderer};
use std::sync::{
    mpsc::{sync_channel, Receiver, SyncSender},
    Arc,
};

enum Effect {
    Flash(MuzzleFlash),
    Sparks(ImpactFx),
}
fn effect(args: &[ScriptValue]) -> Option<Effect> {
    let [name, x, y, z] = args else { return None };
    let pos = [x.as_f64()? as f32, y.as_f64()? as f32, z.as_f64()? as f32];
    if !pos.iter().all(|n| n.is_finite()) {
        return None;
    }
    let id = name.as_str()?;
    match id {
        r"_samples_particles_\flash_light" | r"_samples_particles_\flash_light_red" => {
            let mut flash = MuzzleFlash::new(pos, [0.; 3]);
            flash.color = if id.ends_with("_red") {
                [1., 0.04, 0.02]
            } else {
                [0.18, 1., 0.3]
            };
            Some(Effect::Flash(flash))
        }
        r"crommcruac\electrocute_human" | r"crommcruac\electrocute_crow" => {
            let mut impact = ImpactFx::new(pos, [0., 1., 0.], [0.2, 0.55, 1.]);
            impact.kind = ImpactKind::Sparks;
            Some(Effect::Sparks(impact))
        }
        _ => None,
    }
}
pub struct CampaignFx {
    tx: SyncSender<Effect>,
    rx: Receiver<Effect>,
}
impl CampaignFx {
    pub fn new() -> Self {
        let (tx, rx) = sync_channel(32);
        Self { tx, rx }
    }
    pub fn attach(&self, api: &LuaApi) {
        let tx = self.tx.clone();
        if let Err(e) = api.host().register_fn(
            "__gwe_campaign_fx",
            Arc::new(move |args| {
                Ok(ScriptValue::Bool(
                    effect(args).is_some_and(|e| tx.try_send(e).is_ok()),
                ))
            }),
        ) {
            log::warn!("campaign fx binding: {e}");
        }
    }
    pub fn clear(&self) {
        while self.rx.try_recv().is_ok() {}
    }
    pub fn submit(&self, renderer: &mut Renderer) {
        let mut count = 0;
        for e in self.rx.try_iter().take(32) {
            let accepted = match e {
                Effect::Flash(f) => renderer.push_muzzle_flash(f),
                Effect::Sparks(i) => renderer.push_bullet_impact(i),
            };
            count += usize::from(accepted);
        }
        if count > 0 {
            log::debug!("campaign fx submitted {count}");
        }
    }
}
#[test]
fn campaign_fx_validates_descriptors() {
    let mut args = [
        ScriptValue::Str(r"_samples_particles_\flash_light_red".into()),
        ScriptValue::Int(1),
        ScriptValue::Int(2),
        ScriptValue::Int(3),
    ];
    assert!(
        matches!(effect(&args),Some(Effect::Flash(f)) if f.pos==[1.,2.,3.] && f.color[0]>f.color[1])
    );
    args[0] = ScriptValue::Str(r"crommcruac\electrocute_human".into());
    assert!(matches!(effect(&args), Some(Effect::Sparks(_))));
    args[1] = ScriptValue::Number(f64::NAN);
    assert!(effect(&args).is_none());
    args[0] = ScriptValue::Str("unknown".into());
    args[1] = ScriptValue::Int(0);
    assert!(effect(&args).is_none());
}

#[test]
fn campaign_fx_lua_window_sink_is_bounded() {
    use gwe_lua_api::{LuaApiConfig, XrayCompat};
    let api = LuaApi::open(
        std::env::temp_dir(),
        LuaApiConfig::new().with_xray_compat(XrayCompat::enabled().with_global_script(None)),
    )
    .unwrap();
    let fx = CampaignFx::new();
    fx.attach(&api);
    let count = api
        .eval(
            r#"
        local marker=particles_object([[_samples_particles_\flash_light_red]])
        local count=0
        for n=1,40 do
            if marker:play_at_pos({x=n,y=2,z=3}) then count=count+1 end
        end
        return count
    "#,
        )
        .unwrap();
    assert_eq!(count.as_f64(), Some(32.));
    assert!(matches!(fx.rx.try_recv(),Ok(Effect::Flash(f)) if f.pos==[1.,2.,3.]));
    fx.clear();
    assert!(fx.rx.try_recv().is_err());
}
