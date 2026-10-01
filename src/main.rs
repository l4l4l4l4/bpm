use anyhow::{Context, Result, anyhow, bail};
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use glob::Pattern;
use pipewire as pw;
use pw::{
    proxy::{Listener, ProxyT},
    spa::{
        param::{ParamInfoFlags, ParamType},
        pod::{
            Object, Pod, Property, Value, ValueArray, deserialize::PodDeserializer,
            serialize::PodSerializer,
        },
        sys,
    },
    types::ObjectType,
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, ExitCode, Stdio},
    rc::Rc,
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

const VERSION: &str = "0.1.0";
const SCHEMA_VERSION: u8 = 1;
const MAX_VOLUME_PERCENT: f64 = 150.0;
const MAX_VOLUME_LINEAR: f64 = 3.375;

const EXIT_OK: u8 = 0;
const EXIT_USAGE: u8 = 2;
const EXIT_NOT_FOUND: u8 = 3;
const EXIT_RUNTIME: u8 = 4;

const PW_TIMEOUT: Duration = Duration::from_secs(2);
const PACTL_TIMEOUT: Duration = Duration::from_secs(3);
const NOTICE_TTL: Duration = Duration::from_secs(3);

// ============================================================================
// Domain & Single-Source-of-Truth Volume Math
// ============================================================================

fn linear_to_percent(linear: f64) -> f64 {
    let raw = linear.max(0.0).cbrt() * 100.0;
    (raw * 10.0).round() / 10.0
}

fn percent_to_linear(percent: f64) -> f64 {
    (percent / 100.0).powi(3)
}

fn linear_to_db(linear: f64) -> Option<f64> {
    if linear > 0.0 && linear.is_finite() {
        Some(((20.0 * linear.log10()) * 100.0).round() / 100.0)
    } else {
        None
    }
}

fn is_capture_stream(media_class: &str) -> bool {
    media_class.contains("/Input/")
}

fn stream_target_kind(media_class: &str) -> Kind {
    if is_capture_stream(media_class) {
        Kind::Source
    } else {
        Kind::Sink
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Sink,
    Source,
    Stream,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sink => "sink",
            Self::Source => "source",
            Self::Stream => "stream",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sink" => Some(Self::Sink),
            "source" => Some(Self::Source),
            "stream" => Some(Self::Stream),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct NodeRef {
    id: u32,
    serial: u64,
}

#[derive(Debug, Clone, Serialize)]
struct Channel {
    name: String,
    linear: f64,
    percent: f64,
    db: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct Volume {
    linear: f64,
    percent: f64,
    db: Option<f64>,
    channels: Vec<Channel>,
}

impl Volume {
    fn from_linear(values: &[f64], names: &[String]) -> Self {
        let channels: Vec<Channel> = values
            .iter()
            .enumerate()
            .map(|(idx, &raw)| {
                let linear = if raw.is_finite() && raw >= 0.0 {
                    raw
                } else {
                    0.0
                };
                let name = names
                    .get(idx)
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("ch{idx}"));
                Channel {
                    name,
                    linear,
                    percent: linear_to_percent(linear),
                    db: linear_to_db(linear),
                }
            })
            .collect();
        let linear = if channels.is_empty() {
            0.0
        } else {
            channels.iter().map(|c| c.linear).sum::<f64>() / channels.len() as f64
        };
        Self {
            linear,
            percent: linear_to_percent(linear),
            db: linear_to_db(linear),
            channels,
        }
    }

    fn channel_gains(&self) -> Vec<f64> {
        self.channels.iter().map(|c| c.linear).collect()
    }
}

#[derive(Debug, Clone, Serialize)]
struct AudioObject {
    kind: Kind,
    id: String,
    node: Option<NodeRef>,
    index: Option<u32>,
    name: String,
    description: String,
    app: Option<String>,
    media_class: String,
    volume: Option<Volume>,
    mute: bool,
    is_default: bool,
    device_id: Option<u32>,
    profile_device: Option<i32>,
    targets: Vec<String>,
}

impl AudioObject {
    fn is_policy_device(&self) -> bool {
        matches!(self.kind, Kind::Sink | Kind::Source)
    }

    fn display_label(&self) -> String {
        if self.kind == Kind::Stream {
            match self.app.as_deref() {
                Some(app) if !app.is_empty() && !self.description.eq_ignore_ascii_case(app) => {
                    format!("{app}: {}", self.description)
                }
                _ => self.description.clone(),
            }
        } else {
            self.description.clone()
        }
    }
}

#[derive(Debug, Clone)]
struct Snapshot {
    backend: String,
    objects: Vec<AudioObject>,
}

#[derive(Debug, Clone)]
enum Action {
    Volume {
        object: AudioObject,
        linear: Vec<f64>,
    },
    Mute {
        object: AudioObject,
        muted: bool,
    },
    Default {
        object: AudioObject,
    },
    Move {
        object: AudioObject,
        target: Box<AudioObject>,
    },
}

fn validate_volume(values: &[f64], expected: usize) -> Result<()> {
    if values.is_empty() {
        bail!("volume must specify at least one channel");
    }
    if expected > 0 && values.len() != expected {
        bail!(
            "volume channel count {} does not match object channel count {}",
            values.len(),
            expected
        );
    }
    for &value in values {
        if !value.is_finite() || !(0.0..=MAX_VOLUME_LINEAR).contains(&value) {
            bail!(
                "volume value {value} out of range (must be 0..={MAX_VOLUME_PERCENT}% / 0..={MAX_VOLUME_LINEAR})"
            );
        }
    }
    Ok(())
}

fn unique_device_ids(objects: &mut [AudioObject]) {
    let mut counts: BTreeMap<(Kind, String), usize> = BTreeMap::new();
    for object in objects.iter() {
        if object.kind != Kind::Stream {
            *counts.entry((object.kind, object.id.clone())).or_insert(0) += 1;
        }
    }
    for object in objects.iter_mut() {
        if object.kind != Kind::Stream
            && counts
                .get(&(object.kind, object.id.clone()))
                .is_some_and(|&count| count > 1)
        {
            let suffix = object
                .node
                .as_ref()
                .map(|node| node.serial)
                .or_else(|| object.index.map(u64::from))
                .unwrap_or(0);
            object.id = format!("{}@{suffix}", object.id);
        }
    }
}

// ============================================================================
// Structured Error & Exit Codes
// ============================================================================

#[derive(Debug)]
struct AppError {
    code: &'static str,
    message: String,
    exit_code: u8,
    candidates: Vec<String>,
}

impl AppError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_usage",
            message: message.into(),
            exit_code: EXIT_USAGE,
            candidates: Vec::new(),
        }
    }

    fn ambiguous(selector: &str, mut candidates: Vec<String>) -> Self {
        candidates.sort();
        candidates.dedup();
        Self {
            code: "ambiguous_selector",
            message: format!("selector '{selector}' matched multiple objects"),
            exit_code: EXIT_USAGE,
            candidates,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: "not_found",
            message: message.into(),
            exit_code: EXIT_NOT_FOUND,
            candidates: Vec::new(),
        }
    }

    fn runtime(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            exit_code: EXIT_RUNTIME,
            candidates: Vec::new(),
        }
    }

    fn from_backend(err: anyhow::Error) -> Self {
        let message = format!("{err:#}");
        let code = if message.contains("backend_unavailable") || message.contains("pactl_missing") {
            "backend_unavailable"
        } else if message.contains("unsupported") {
            "unsupported"
        } else {
            "write_failed"
        };
        Self::runtime(code, message)
    }
}

#[derive(Serialize)]
struct ErrorEnvelope {
    schema_version: u8,
    backend: Option<String>,
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
    exit_code: u8,
    candidates: Vec<String>,
}

// ============================================================================
// Backend Abstraction
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendMode {
    Auto,
    Native,
    Pulse,
}

impl BackendMode {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "auto" => Some(Self::Auto),
            "native" => Some(Self::Native),
            "pulse" => Some(Self::Pulse),
            _ => None,
        }
    }
}

enum Backend {
    Native(NativeBackend),
    Pulse(PulseBackend),
}

impl Backend {
    fn connect(mode: BackendMode) -> Result<Self> {
        match mode {
            BackendMode::Auto => match NativeBackend::connect() {
                Ok(native) => Ok(Self::Native(native)),
                Err(native_err) => match PulseBackend::connect() {
                    Ok(pulse) => Ok(Self::Pulse(pulse)),
                    Err(pulse_err) => bail!(
                        "backend_unavailable: native PipeWire failed ({native_err:#}); Pulse fallback failed ({pulse_err:#})"
                    ),
                },
            },
            BackendMode::Native => {
                Ok(Self::Native(NativeBackend::connect().map_err(|e| {
                    anyhow!("backend_unavailable: native PipeWire failed: {e:#}")
                })?))
            }
            BackendMode::Pulse => {
                Ok(Self::Pulse(PulseBackend::connect().map_err(|e| {
                    anyhow!("backend_unavailable: Pulse fallback failed: {e:#}")
                })?))
            }
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Native(_) => "pipewire-native",
            Self::Pulse(pulse) => &pulse.backend,
        }
    }

    fn snapshot(&mut self) -> Result<Snapshot> {
        match self {
            Self::Native(native) => native.snapshot(),
            Self::Pulse(pulse) => pulse.snapshot(),
        }
    }

    fn execute(&mut self, action: &Action) -> Result<()> {
        match self {
            Self::Native(native) => native.execute(action),
            Self::Pulse(pulse) => pulse.execute(action),
        }
    }
}

// ============================================================================
// Native PipeWire Backend
// ============================================================================

type Props = BTreeMap<String, String>;

fn prop_str<'a>(props: &'a Props, key: &str) -> Option<&'a str> {
    props.get(key).map(String::as_str)
}

fn prop_num<T: std::str::FromStr>(props: &Props, key: &str) -> Option<T> {
    prop_str(props, key)?.parse().ok()
}

fn dict_to_props(dict: &pw::spa::utils::dict::DictRef) -> Props {
    dict.iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn pod_prop(object: &Object, key: u32) -> Option<&Value> {
    object
        .properties
        .iter()
        .find(|p| p.key == key)
        .map(|p| &p.value)
}

fn pod_int(value: Option<&Value>) -> Option<i32> {
    match value? {
        Value::Int(v) => Some(*v),
        _ => None,
    }
}

#[derive(Default)]
struct NodeParams {
    volumes: Vec<f64>,
    names: Vec<String>,
    scalar: Option<f64>,
    mute: bool,
    has_mute: bool,
}

impl NodeParams {
    fn update(&mut self, object: &Object) {
        for prop in &object.properties {
            match (prop.key, &prop.value) {
                (sys::SPA_PROP_channelVolumes, Value::ValueArray(ValueArray::Float(values))) => {
                    self.volumes.clear();
                    self.volumes.extend(values.iter().map(|v| f64::from(*v)));
                }
                (sys::SPA_PROP_volume, Value::Float(v)) => {
                    self.scalar = Some(f64::from(*v));
                }
                (sys::SPA_PROP_channelMap, Value::ValueArray(ValueArray::Id(values))) => {
                    self.names.clear();
                    self.names.extend(values.iter().map(|v| channel_name(v.0)));
                }
                (sys::SPA_PROP_mute, Value::Bool(v)) => {
                    self.mute = *v;
                    self.has_mute = true;
                }
                _ => {}
            }
        }
    }

    fn values(&self, count: usize) -> Cow<'_, [f64]> {
        if !self.volumes.is_empty() {
            Cow::Borrowed(&self.volumes)
        } else if let Some(value) = self.scalar {
            Cow::Owned(vec![value; count.max(1)])
        } else {
            Cow::Borrowed(&[])
        }
    }
}

#[derive(Default)]
struct NodeData {
    params: NodeParams,
    flags: BTreeMap<u32, ParamInfoFlags>,
    subscribed: bool,
    error: Option<String>,
}

struct ActiveRoute {
    index: i32,
    params: NodeParams,
}

#[derive(Default)]
struct CardData {
    profile: Option<i32>,
    active_routes: BTreeMap<i32, ActiveRoute>,
    flags: BTreeMap<u32, ParamInfoFlags>,
    subscriptions: Vec<ParamType>,
}

impl CardData {
    fn update(&mut self, id: ParamType, object: &Object) {
        if id == ParamType::Profile {
            let next_profile = pod_int(pod_prop(object, sys::SPA_PARAM_PROFILE_index));
            if self.profile.is_some() && next_profile != self.profile {
                self.active_routes.clear();
            }
            self.profile = next_profile;
        } else if id == ParamType::Route
            && let (Some(device), Some(index)) = (
                pod_int(pod_prop(object, sys::SPA_PARAM_ROUTE_device)),
                pod_int(pod_prop(object, sys::SPA_PARAM_ROUTE_index)),
            )
        {
            let entry = self
                .active_routes
                .entry(device)
                .or_insert_with(|| ActiveRoute {
                    index,
                    params: NodeParams::default(),
                });
            if entry.index != index {
                entry.index = index;
                entry.params = NodeParams::default();
            }
            if let Some(Value::Object(props)) = pod_prop(object, sys::SPA_PARAM_ROUTE_props) {
                entry.params.update(props);
            }
        }
    }
}

struct LinkInfo {
    output_node: u32,
    input_node: u32,
    errored: bool,
}

#[derive(Deserialize)]
struct DefaultMetadataJson {
    name: String,
}

#[derive(Serialize)]
struct DefaultMetadataSet<'a> {
    name: &'a str,
}

#[derive(Default)]
struct PwState {
    globals: BTreeMap<u32, Props>,
    nodes: BTreeMap<u32, NodeData>,
    cards: BTreeMap<u32, CardData>,
    links: BTreeMap<u32, LinkInfo>,
    metadata: BTreeMap<(u32, String), String>,
    metadata_id: Option<u32>,
    requests: u64,
    done: Option<pw::spa::utils::result::AsyncSeq>,
    pending_binds: BTreeMap<u32, u32>,
    errors: Vec<String>,
    fatal: Option<String>,
}

impl PwState {
    fn record_error(&mut self, id: u32, seq: i32, res: i32, message: &str) -> Option<u32> {
        if id != pw::core::PW_ID_CORE
            && matches!(res, -2 | -116)
            && let Some(global) = self.pending_binds.remove(&id)
        {
            self.remove(global);
            return Some(global);
        }
        let error = format!("PipeWire object {id}, request {seq}, error {res}: {message}");
        if id == pw::core::PW_ID_CORE {
            self.fatal = Some(error.clone());
        }
        self.errors.push(error);
        None
    }

    fn remove(&mut self, id: u32) {
        self.globals.remove(&id);
        self.nodes.remove(&id);
        self.cards.remove(&id);
        self.links.remove(&id);
        if self.metadata_id == Some(id) {
            self.metadata_id = None;
            self.metadata.clear();
        }
    }

    fn route(&self, node: u32) -> Option<(u32, i32, &ActiveRoute)> {
        let props = self.globals.get(&node)?;
        let device = prop_num(props, "device.id")?;
        let profile_device = prop_num(props, "card.profile.device")?;
        let active = self
            .cards
            .get(&device)?
            .active_routes
            .get(&profile_device)?;
        Some((device, profile_device, active))
    }

    fn volume_params(&self, node: u32) -> Option<&NodeParams> {
        let params = &self.nodes.get(&node)?.params;
        self.route(node)
            .map(|(_, _, route)| &route.params)
            .filter(|p| !p.volumes.is_empty() || p.scalar.is_some())
            .or(Some(params))
    }

    fn mute(&self, node: u32) -> bool {
        self.route(node)
            .map(|(_, _, route)| &route.params)
            .filter(|p| p.has_mute)
            .or_else(|| self.nodes.get(&node).map(|n| &n.params))
            .is_some_and(|p| p.mute)
    }

    fn default_name(&self, kind: Kind) -> Option<String> {
        let key = match kind {
            Kind::Sink => "default.audio.sink",
            Kind::Source => "default.audio.source",
            Kind::Stream => return None,
        };
        let raw = self.metadata.get(&(0, key.to_owned()))?;
        serde_json::from_str::<DefaultMetadataJson>(raw)
            .ok()
            .map(|v| v.name)
    }
}

struct Retired {
    _listeners: Vec<Box<dyn Listener>>,
    _node: Option<Rc<pw::node::Node>>,
    _device: Option<Rc<pw::device::Device>>,
    _link: Option<pw::link::Link>,
    _metadata: Option<Rc<pw::metadata::Metadata>>,
}

#[derive(Default)]
struct PwHandles {
    nodes: BTreeMap<u32, Rc<pw::node::Node>>,
    devices: BTreeMap<u32, Rc<pw::device::Device>>,
    links: BTreeMap<u32, pw::link::Link>,
    metadata: BTreeMap<u32, Rc<pw::metadata::Metadata>>,
    listeners: BTreeMap<u32, Vec<Box<dyn Listener>>>,
    retired: Vec<Retired>,
}

impl PwHandles {
    fn remove(&mut self, id: u32) {
        let retired = Retired {
            _listeners: self.listeners.remove(&id).unwrap_or_default(),
            _node: self.nodes.remove(&id),
            _device: self.devices.remove(&id),
            _link: self.links.remove(&id),
            _metadata: self.metadata.remove(&id),
        };
        if !retired._listeners.is_empty()
            || retired._node.is_some()
            || retired._device.is_some()
            || retired._link.is_some()
            || retired._metadata.is_some()
        {
            self.retired.push(retired);
        }
    }
}

struct NativeBackend {
    _registry_listener: pw::registry::Listener,
    _core_listener: pw::core::Listener,
    handles: Rc<RefCell<PwHandles>>,
    state: Rc<RefCell<PwState>>,
    _registry: pw::registry::RegistryRc,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    main_loop: pw::main_loop::MainLoopRc,
}

impl NativeBackend {
    fn connect() -> Result<Self> {
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&main_loop, None)?;
        let core = context.connect_rc(Some(pw::properties::properties! {
            "application.name" => "bpm"
        }))?;
        let registry = core.get_registry_rc()?;
        let state = Rc::new(RefCell::new(PwState::default()));
        let handles = Rc::new(RefCell::new(PwHandles::default()));

        let done_state = state.clone();
        let error_state = state.clone();
        let error_handles = handles.clone();
        let core_listener = core
            .add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE {
                    done_state.borrow_mut().done = Some(seq);
                }
            })
            .error(move |id, seq, res, message| {
                let disappeared = error_state.borrow_mut().record_error(id, seq, res, message);
                if let Some(global) = disappeared {
                    error_handles.borrow_mut().remove(global);
                }
            })
            .register();

        let global_state = state.clone();
        let global_handles = handles.clone();
        let weak_registry = registry.downgrade();
        let remove_state = state.clone();
        let remove_handles = handles.clone();

        let registry_listener = registry
            .add_listener_local()
            .global(move |global| {
                let Some(registry) = weak_registry.upgrade() else {
                    return;
                };
                let props = global.props.map(dict_to_props).unwrap_or_default();
                let id = global.id;
                global_state.borrow_mut().globals.insert(id, props);

                let bind = || -> Result<()> {
                    match global.type_ {
                        ObjectType::Node => {
                            let node = Rc::new(registry.bind::<pw::node::Node, _>(global)?);
                            global_state
                                .borrow_mut()
                                .nodes
                                .insert(id, NodeData::default());
                            let info_state = global_state.clone();
                            let param_state = global_state.clone();
                            let weak_node = Rc::downgrade(&node);
                            let listener = node
                                .add_listener_local()
                                .info(move |info| {
                                    let mut st = info_state.borrow_mut();
                                    if let Some(props) = info.props() {
                                        st.globals
                                            .entry(id)
                                            .or_default()
                                            .extend(dict_to_props(props));
                                    }
                                    let Some(data) = st.nodes.get_mut(&id) else {
                                        return;
                                    };
                                    data.error = match info.state() {
                                        pw::node::NodeState::Error(e) => Some(e.to_owned()),
                                        _ => None,
                                    };
                                    for param in info.params() {
                                        data.flags.insert(param.id().as_raw(), param.flags());
                                    }
                                    let params_changed = info
                                        .change_mask()
                                        .contains(pw::node::NodeChangeMask::PARAMS);
                                    let props_readable = data
                                        .flags
                                        .get(&sys::SPA_PARAM_Props)
                                        .is_some_and(|f| f.contains(ParamInfoFlags::READ));
                                    let subscribe = !data.subscribed && props_readable;
                                    let enumerate = props_readable && (subscribe || params_changed);
                                    if subscribe {
                                        data.subscribed = true;
                                    }
                                    if subscribe || enumerate {
                                        st.requests += 1;
                                    }
                                    drop(st);
                                    if let Some(node) = weak_node.upgrade() {
                                        if subscribe {
                                            node.subscribe_params(&[ParamType::Props]);
                                        }
                                        if enumerate {
                                            node.enum_params(
                                                0,
                                                Some(ParamType::Props),
                                                0,
                                                u32::MAX,
                                            );
                                        }
                                    }
                                })
                                .param(move |_, param_id, _, _, pod| {
                                    if param_id == ParamType::Props {
                                        receive_pod(&param_state, pod, |st, object| {
                                            if let Some(node) = st.nodes.get_mut(&id) {
                                                node.params.update(object);
                                            }
                                        });
                                    }
                                })
                                .register();
                            let local_id = node.upcast_ref().id();
                            global_state.borrow_mut().pending_binds.insert(local_id, id);
                            let bound_state = global_state.clone();
                            let bound_listener = node
                                .upcast_ref()
                                .add_listener_local()
                                .bound(move |_| {
                                    bound_state.borrow_mut().pending_binds.remove(&local_id);
                                })
                                .register();
                            let mut h = global_handles.borrow_mut();
                            h.listeners
                                .insert(id, vec![Box::new(listener), Box::new(bound_listener)]);
                            h.nodes.insert(id, node);
                        }
                        ObjectType::Device => {
                            let device = Rc::new(registry.bind::<pw::device::Device, _>(global)?);
                            global_state
                                .borrow_mut()
                                .cards
                                .insert(id, CardData::default());
                            let info_state = global_state.clone();
                            let param_state = global_state.clone();
                            let weak_device = Rc::downgrade(&device);
                            let listener = device
                                .add_listener_local()
                                .info(move |info| {
                                    let mut enumerate = Vec::new();
                                    let mut subscribe = Vec::new();
                                    let mut st = info_state.borrow_mut();
                                    if let Some(props) = info.props() {
                                        st.globals
                                            .entry(id)
                                            .or_default()
                                            .extend(dict_to_props(props));
                                    }
                                    let params_changed = info
                                        .change_mask()
                                        .contains(pw::device::DeviceChangeMask::PARAMS);
                                    if let Some(card) = st.cards.get_mut(&id) {
                                        for param in info.params() {
                                            let param_id = param.id();
                                            let flags = param.flags();
                                            let prev = card.flags.insert(param_id.as_raw(), flags);
                                            if !flags.contains(ParamInfoFlags::READ) {
                                                continue;
                                            }
                                            if param_id == ParamType::Profile
                                                || param_id == ParamType::Route
                                            {
                                                if prev.is_none() || params_changed {
                                                    enumerate.push(param_id);
                                                }
                                                subscribe.push(param_id);
                                            }
                                        }
                                        if subscribe == card.subscriptions {
                                            subscribe.clear();
                                        } else {
                                            card.subscriptions = subscribe.clone();
                                        }
                                    }
                                    if !enumerate.is_empty() || !subscribe.is_empty() {
                                        st.requests += 1;
                                    }
                                    drop(st);
                                    if let Some(device) = weak_device.upgrade() {
                                        if !subscribe.is_empty() {
                                            device.subscribe_params(&subscribe);
                                        }
                                        for param_id in enumerate {
                                            device.enum_params(0, Some(param_id), 0, u32::MAX);
                                        }
                                    }
                                })
                                .param(move |_, param_id, _, _, pod| {
                                    if param_id == ParamType::Profile
                                        || param_id == ParamType::Route
                                    {
                                        receive_pod(&param_state, pod, |st, object| {
                                            if let Some(card) = st.cards.get_mut(&id) {
                                                card.update(param_id, object);
                                            }
                                        });
                                    }
                                })
                                .register();
                            let local_id = device.upcast_ref().id();
                            global_state.borrow_mut().pending_binds.insert(local_id, id);
                            let bound_state = global_state.clone();
                            let bound_listener = device
                                .upcast_ref()
                                .add_listener_local()
                                .bound(move |_| {
                                    bound_state.borrow_mut().pending_binds.remove(&local_id);
                                })
                                .register();
                            let mut h = global_handles.borrow_mut();
                            h.listeners
                                .insert(id, vec![Box::new(listener), Box::new(bound_listener)]);
                            h.devices.insert(id, device);
                        }
                        ObjectType::Link => {
                            let link: pw::link::Link = registry.bind(global)?;
                            let info_state = global_state.clone();
                            let listener = link
                                .add_listener_local()
                                .info(move |info| {
                                    let errored =
                                        matches!(info.state(), pw::link::LinkState::Error(_));
                                    info_state.borrow_mut().links.insert(
                                        id,
                                        LinkInfo {
                                            output_node: info.output_node_id(),
                                            input_node: info.input_node_id(),
                                            errored,
                                        },
                                    );
                                })
                                .register();
                            let local_id = link.upcast_ref().id();
                            global_state.borrow_mut().pending_binds.insert(local_id, id);
                            let bound_state = global_state.clone();
                            let bound_listener = link
                                .upcast_ref()
                                .add_listener_local()
                                .bound(move |_| {
                                    bound_state.borrow_mut().pending_binds.remove(&local_id);
                                })
                                .register();
                            let mut h = global_handles.borrow_mut();
                            h.listeners
                                .insert(id, vec![Box::new(listener), Box::new(bound_listener)]);
                            h.links.insert(id, link);
                        }
                        ObjectType::Metadata => {
                            let is_default = global_state
                                .borrow()
                                .globals
                                .get(&id)
                                .and_then(|p| prop_str(p, "metadata.name"))
                                == Some("default");
                            if !is_default {
                                return Ok(());
                            }
                            let metadata =
                                Rc::new(registry.bind::<pw::metadata::Metadata, _>(global)?);
                            global_state.borrow_mut().metadata_id = Some(id);
                            let property_state = global_state.clone();
                            let listener = metadata
                                .add_listener_local()
                                .property(move |subject, key, _, value| {
                                    let mut st = property_state.borrow_mut();
                                    if let Some(key) = key {
                                        if let Some(value) = value {
                                            st.metadata.insert(
                                                (subject, key.to_owned()),
                                                value.to_owned(),
                                            );
                                        } else {
                                            st.metadata.remove(&(subject, key.to_owned()));
                                        }
                                    } else {
                                        st.metadata.retain(|(s, _), _| *s != subject);
                                    }
                                    0
                                })
                                .register();
                            let local_id = metadata.upcast_ref().id();
                            global_state.borrow_mut().pending_binds.insert(local_id, id);
                            let bound_state = global_state.clone();
                            let bound_listener = metadata
                                .upcast_ref()
                                .add_listener_local()
                                .bound(move |_| {
                                    bound_state.borrow_mut().pending_binds.remove(&local_id);
                                })
                                .register();
                            let mut h = global_handles.borrow_mut();
                            h.listeners
                                .insert(id, vec![Box::new(listener), Box::new(bound_listener)]);
                            h.metadata.insert(id, metadata);
                        }
                        _ => return Ok(()),
                    }
                    global_state.borrow_mut().requests += 1;
                    Ok(())
                };

                if let Err(error) = bind() {
                    global_state
                        .borrow_mut()
                        .errors
                        .push(format!("binding PipeWire global {id}: {error:#}"));
                }
            })
            .global_remove(move |id| {
                remove_handles.borrow_mut().remove(id);
                remove_state.borrow_mut().remove(id);
            })
            .register();

        let mut backend = Self {
            _registry_listener: registry_listener,
            _core_listener: core_listener,
            handles,
            state,
            _registry: registry,
            core,
            _context: context,
            main_loop,
        };
        backend.settle()?;
        Ok(backend)
    }

    fn check_errors(&self) -> Result<()> {
        let mut st = self.state.borrow_mut();
        if let Some(error) = &st.fatal {
            bail!("backend_unavailable: {error}");
        }
        if !st.errors.is_empty() {
            bail!("{}", std::mem::take(&mut st.errors).join("; "));
        }
        Ok(())
    }

    fn wait_until(
        &mut self,
        deadline: Instant,
        predicate: impl Fn(&PwState) -> bool,
    ) -> Result<()> {
        loop {
            self.check_errors()?;
            if predicate(&self.state.borrow()) {
                return Ok(());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                bail!(
                    "PipeWire operation timed out after {} seconds",
                    PW_TIMEOUT.as_secs()
                );
            };
            if self
                .main_loop
                .loop_()
                .iterate(pw::loop_::Timeout::Finite(remaining))
                < 0
            {
                self.state.borrow_mut().fatal = Some("event loop failed / connection lost".into());
            }
        }
    }

    fn wait_briefly(
        &mut self,
        timeout: Duration,
        predicate: impl Fn(&PwState) -> bool,
    ) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            self.check_errors()?;
            if predicate(&self.state.borrow()) {
                return Ok(true);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(false);
            };
            if self
                .main_loop
                .loop_()
                .iterate(pw::loop_::Timeout::Finite(remaining))
                < 0
            {
                self.state.borrow_mut().fatal = Some("event loop failed / connection lost".into());
            }
        }
    }

    fn settle(&mut self) -> Result<()> {
        let deadline = Instant::now() + PW_TIMEOUT;
        loop {
            self.check_errors()?;
            let requests = self.state.borrow().requests;
            let pending = self.core.sync(0)?;
            self.wait_until(deadline, |st| st.done == Some(pending))?;
            if self.state.borrow().requests == requests {
                self.state.borrow_mut().pending_binds.clear();
                self.handles.borrow_mut().retired.clear();
                return Ok(());
            }
        }
    }

    fn snapshot(&mut self) -> Result<Snapshot> {
        self.settle()?;
        let st = self.state.borrow();
        let sink_default = st.default_name(Kind::Sink);
        let source_default = st.default_name(Kind::Source);
        let mut objects = Vec::new();

        for (&id, node) in &st.nodes {
            let Some(props) = st.globals.get(&id) else {
                continue;
            };
            let class = prop_str(props, "media.class").unwrap_or("");
            let kind = if class.starts_with("Audio/Sink") {
                Kind::Sink
            } else if class.starts_with("Audio/Source") {
                Kind::Source
            } else if class == "Stream/Output/Audio" || class == "Stream/Input/Audio" {
                Kind::Stream
            } else {
                continue;
            };
            let Some(serial) = prop_num::<u64>(props, "object.serial") else {
                continue;
            };
            let name = prop_str(props, "node.name")
                .or_else(|| prop_str(props, "object.path"))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("node-{id}"));
            let app = if kind == Kind::Stream {
                prop_str(props, "application.name").map(str::to_owned)
            } else {
                None
            };
            let description = prop_str(props, "node.description")
                .or_else(|| prop_str(props, "media.name"))
                .or(app.as_deref())
                .unwrap_or(&name)
                .to_owned();
            let params = st.volume_params(id).unwrap_or(&node.params);
            let names: Cow<'_, [String]> = if !params.names.is_empty() {
                Cow::Borrowed(params.names.as_slice())
            } else if !node.params.names.is_empty() {
                Cow::Borrowed(node.params.names.as_slice())
            } else {
                Cow::Owned(
                    prop_str(props, "audio.position")
                        .map(position_names)
                        .unwrap_or_default(),
                )
            };
            let count = prop_num::<usize>(props, "audio.channels").unwrap_or(names.len());
            let values = params.values(count);
            let volume = (!values.is_empty()).then(|| Volume::from_linear(&values, &names));
            let is_default = match kind {
                Kind::Sink => sink_default.as_deref() == Some(name.as_str()),
                Kind::Source => source_default.as_deref() == Some(name.as_str()),
                Kind::Stream => false,
            };
            let object_id = if kind == Kind::Stream {
                format!("{name}@{serial}")
            } else {
                name.clone()
            };

            objects.push(AudioObject {
                kind,
                id: object_id,
                node: Some(NodeRef { id, serial }),
                index: None,
                name,
                description,
                app,
                media_class: class.to_owned(),
                volume,
                mute: st.mute(id),
                is_default,
                device_id: prop_num(props, "device.id"),
                profile_device: prop_num(props, "card.profile.device"),
                targets: Vec::new(),
            });
        }

        unique_device_ids(&mut objects);

        let node_objects: BTreeMap<u32, usize> = objects
            .iter()
            .enumerate()
            .filter_map(|(idx, obj)| obj.node.as_ref().map(|n| (n.id, idx)))
            .collect();

        for link in st.links.values().filter(|l| !l.errored) {
            let (Some(&out_idx), Some(&in_idx)) = (
                node_objects.get(&link.output_node),
                node_objects.get(&link.input_node),
            ) else {
                continue;
            };
            let (Some(out_obj), Some(in_obj)) = (objects.get(out_idx), objects.get(in_idx)) else {
                continue;
            };
            let pair = match (out_obj.kind, in_obj.kind) {
                (Kind::Stream, Kind::Sink | Kind::Source) => Some((out_idx, in_obj.id.clone())),
                (Kind::Sink | Kind::Source, Kind::Stream) => Some((in_idx, out_obj.id.clone())),
                _ => None,
            };
            if let Some((stream_idx, target_id)) = pair
                && let Some(stream) = objects.get_mut(stream_idx)
                && !stream.targets.contains(&target_id)
            {
                stream.targets.push(target_id);
            }
        }

        Ok(Snapshot {
            backend: "pipewire-native".to_owned(),
            objects,
        })
    }

    fn resolve_node(&self, object: &AudioObject) -> Result<(u32, u64)> {
        let node = object
            .node
            .as_ref()
            .ok_or_else(|| anyhow!("native action requires a node reference"))?;
        let st = self.state.borrow();
        let props = st
            .globals
            .get(&node.id)
            .ok_or_else(|| anyhow!("object disappeared: {}", object.id))?;
        if prop_num::<u64>(props, "object.serial") != Some(node.serial)
            || !st.nodes.contains_key(&node.id)
        {
            bail!("object identity changed: {}", object.id);
        }
        if let Some(error) = st.nodes.get(&node.id).and_then(|n| n.error.as_deref()) {
            bail!("node {} is in error: {error}", object.id);
        }
        Ok((node.id, node.serial))
    }

    fn metadata(&self) -> Result<Rc<pw::metadata::Metadata>> {
        let id = self.state.borrow().metadata_id.ok_or_else(|| {
            anyhow!(
                "default metadata unavailable; a session manager (e.g. WirePlumber) is required"
            )
        })?;
        self.handles
            .borrow()
            .metadata
            .get(&id)
            .cloned()
            .ok_or_else(|| anyhow!("default metadata disappeared"))
    }

    fn device_param(&self, device_id: u32, param: ParamType, object: Object) -> Result<()> {
        let writable = self
            .state
            .borrow()
            .cards
            .get(&device_id)
            .and_then(|c| c.flags.get(&param.as_raw()))
            .is_some_and(|f| f.contains(ParamInfoFlags::WRITE));
        if !writable {
            bail!("device {device_id} does not expose writable {param:?}");
        }
        let device = self
            .handles
            .borrow()
            .devices
            .get(&device_id)
            .cloned()
            .ok_or_else(|| anyhow!("device disappeared"))?;
        with_pod(object, |pod| device.set_param(param, 0, pod))
    }

    fn set_props(&self, node_id: u32, properties: Vec<Property>) -> Result<()> {
        let props = Object {
            type_: sys::SPA_TYPE_OBJECT_Props,
            id: sys::SPA_PARAM_Props,
            properties,
        };
        let route = self
            .state
            .borrow()
            .route(node_id)
            .map(|(dev, prof_dev, route)| (dev, prof_dev, route.index));
        if let Some((device_id, profile_device, index)) = route {
            self.device_param(
                device_id,
                ParamType::Route,
                route_object(index, profile_device, Some(props)),
            )
        } else {
            let writable = self
                .state
                .borrow()
                .nodes
                .get(&node_id)
                .and_then(|n| n.flags.get(&sys::SPA_PARAM_Props))
                .is_some_and(|f| f.contains(ParamInfoFlags::WRITE));
            if !writable {
                bail!("node {node_id} has no writable Props");
            }
            let node = self
                .handles
                .borrow()
                .nodes
                .get(&node_id)
                .cloned()
                .ok_or_else(|| anyhow!("node disappeared"))?;
            with_pod(props, |pod| node.set_param(ParamType::Props, 0, pod))
        }
    }

    fn execute(&mut self, action: &Action) -> Result<()> {
        self.settle()?;
        match action {
            Action::Volume { object, linear } => {
                let (id, _) = self.resolve_node(object)?;
                let (count, prev_volumes) = {
                    let st = self.state.borrow();
                    let props = st
                        .globals
                        .get(&id)
                        .ok_or_else(|| anyhow!("object disappeared: {}", object.id))?;
                    let params = st
                        .volume_params(id)
                        .ok_or_else(|| anyhow!("object has no volume"))?;
                    let vals = params.values(
                        prop_num::<usize>(props, "audio.channels").unwrap_or(params.names.len()),
                    );
                    (vals.len(), vals.into_owned())
                };
                validate_volume(linear, count)?;
                self.set_props(
                    id,
                    vec![Property::new(
                        sys::SPA_PROP_channelVolumes,
                        Value::ValueArray(ValueArray::Float(
                            linear.iter().map(|&v| v as f32).collect(),
                        )),
                    )],
                )?;
                self.settle()?;
                let changed_request = prev_volumes.len() != linear.len()
                    || prev_volumes
                        .iter()
                        .zip(linear)
                        .any(|(a, b)| (a - b).abs() > 0.0005);
                if changed_request {
                    let _ = self.wait_briefly(Duration::from_millis(250), |st| {
                        st.volume_params(id).is_some_and(|p| {
                            p.volumes.len() == linear.len()
                                && (p
                                    .volumes
                                    .iter()
                                    .zip(linear)
                                    .all(|(a, b)| (a - b).abs() <= 0.005 * b.abs().max(1.0))
                                    || p.volumes
                                        .iter()
                                        .zip(&prev_volumes)
                                        .any(|(a, b)| (a - b).abs() > 0.0005))
                        })
                    })?;
                }
            }
            Action::Mute { object, muted } => {
                let (id, _) = self.resolve_node(object)?;
                self.set_props(
                    id,
                    vec![Property::new(sys::SPA_PROP_mute, Value::Bool(*muted))],
                )?;
                self.settle()?;
                let _ = self.wait_briefly(Duration::from_millis(500), |st| {
                    st.nodes.contains_key(&id) && st.mute(id) == *muted
                })?;
            }
            Action::Default { object } => {
                if !object.is_policy_device() {
                    bail!("streams cannot be set as default devices");
                }
                let _ = self.resolve_node(object)?;
                let key = match object.kind {
                    Kind::Sink => "default.configured.audio.sink",
                    Kind::Source => "default.configured.audio.source",
                    Kind::Stream => bail!("streams cannot be set as default devices"),
                };
                let value = serde_json::to_string(&DefaultMetadataSet { name: &object.name })?;
                self.metadata()?
                    .set_property(0, key, Some("Spa:String:JSON"), Some(&value));
                self.settle()?;
                let _ = self.wait_briefly(Duration::from_millis(500), |st| {
                    st.default_name(object.kind).as_deref() == Some(object.name.as_str())
                })?;
            }
            Action::Move { object, target } => {
                if object.kind != Kind::Stream {
                    bail!("only streams can be moved");
                }
                if !target.is_policy_device() {
                    bail!("target '{}' is not a movable sink or source", target.id);
                }
                let (id, _) = self.resolve_node(object)?;
                let (target_id, target_serial) = self.resolve_node(target)?;
                let capture = is_capture_stream(&object.media_class);
                if target.kind != stream_target_kind(&object.media_class) {
                    bail!("stream and target directions do not match");
                }
                if self
                    .state
                    .borrow()
                    .globals
                    .get(&id)
                    .is_some_and(|p| prop_str(p, "node.dont-move") == Some("true"))
                {
                    bail!("stream '{}' forbids moving (node.dont-move)", object.id);
                }
                let serial = target_serial.to_string();
                self.metadata()?
                    .set_property(id, "target.object", Some("Spa:Id"), Some(&serial));
                self.settle()?;
                let _ = self.wait_briefly(Duration::from_millis(500), |st| {
                    st.links.values().any(|link| {
                        !link.errored
                            && if capture {
                                link.output_node == target_id && link.input_node == id
                            } else {
                                link.output_node == id && link.input_node == target_id
                            }
                    })
                })?;
            }
        }
        Ok(())
    }
}

fn receive_pod(
    state: &Rc<RefCell<PwState>>,
    pod: Option<&Pod>,
    apply: impl FnOnce(&mut PwState, &Object),
) {
    let Some(pod) = pod else { return };
    match PodDeserializer::deserialize_from::<Value>(pod.as_bytes()) {
        Ok((_, Value::Object(object))) => apply(&mut state.borrow_mut(), &object),
        Ok(_) => state
            .borrow_mut()
            .errors
            .push("PipeWire parameter was not a SPA object".to_owned()),
        Err(error) => state
            .borrow_mut()
            .errors
            .push(format!("decoding PipeWire parameter: {error:?}")),
    }
}

#[repr(align(8))]
struct PodBuffer([u8; 8192]);

fn with_pod(object: Object, apply: impl FnOnce(&Pod)) -> Result<()> {
    let mut buffer = PodBuffer([0; 8192]);
    let (_, length) =
        PodSerializer::serialize(Cursor::new(&mut buffer.0[..]), &Value::Object(object))
            .map_err(|e| anyhow!("encoding SPA parameter: {e:?}"))?;
    let bytes = buffer
        .0
        .get(..length as usize)
        .ok_or_else(|| anyhow!("encoded SPA pod exceeded buffer size"))?;
    let pod = Pod::from_bytes(bytes).ok_or_else(|| anyhow!("encoded SPA pod was truncated"))?;
    apply(pod);
    Ok(())
}

fn route_object(index: i32, device: i32, props: Option<Object>) -> Object {
    let mut properties = vec![
        Property::new(sys::SPA_PARAM_ROUTE_index, Value::Int(index)),
        Property::new(sys::SPA_PARAM_ROUTE_device, Value::Int(device)),
        Property::new(sys::SPA_PARAM_ROUTE_save, Value::Bool(true)),
    ];
    if let Some(props) = props {
        properties.push(Property::new(
            sys::SPA_PARAM_ROUTE_props,
            Value::Object(props),
        ));
    }
    Object {
        type_: sys::SPA_TYPE_OBJECT_ParamRoute,
        id: sys::SPA_PARAM_Route,
        properties,
    }
}

fn position_names(value: &str) -> Vec<String> {
    value
        .split(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | ',' | '"'))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn channel_name(id: u32) -> String {
    let name = match id {
        sys::SPA_AUDIO_CHANNEL_UNKNOWN => "UNKNOWN",
        sys::SPA_AUDIO_CHANNEL_NA => "NA",
        sys::SPA_AUDIO_CHANNEL_MONO => "MONO",
        sys::SPA_AUDIO_CHANNEL_FL => "FL",
        sys::SPA_AUDIO_CHANNEL_FR => "FR",
        sys::SPA_AUDIO_CHANNEL_FC => "FC",
        sys::SPA_AUDIO_CHANNEL_LFE => "LFE",
        sys::SPA_AUDIO_CHANNEL_SL => "SL",
        sys::SPA_AUDIO_CHANNEL_SR => "SR",
        sys::SPA_AUDIO_CHANNEL_RL => "RL",
        sys::SPA_AUDIO_CHANNEL_RR => "RR",
        sys::SPA_AUDIO_CHANNEL_RC => "RC",
        sys::SPA_AUDIO_CHANNEL_FLC => "FLC",
        sys::SPA_AUDIO_CHANNEL_FRC => "FRC",
        sys::SPA_AUDIO_CHANNEL_TC => "TC",
        sys::SPA_AUDIO_CHANNEL_TFL => "TFL",
        sys::SPA_AUDIO_CHANNEL_TFC => "TFC",
        sys::SPA_AUDIO_CHANNEL_TFR => "TFR",
        sys::SPA_AUDIO_CHANNEL_TRL => "TRL",
        sys::SPA_AUDIO_CHANNEL_TRC => "TRC",
        sys::SPA_AUDIO_CHANNEL_TRR => "TRR",
        sys::SPA_AUDIO_CHANNEL_RLC => "RLC",
        sys::SPA_AUDIO_CHANNEL_RRC => "RRC",
        sys::SPA_AUDIO_CHANNEL_FLW => "FLW",
        sys::SPA_AUDIO_CHANNEL_FRW => "FRW",
        sys::SPA_AUDIO_CHANNEL_LFE2 => "LFE2",
        sys::SPA_AUDIO_CHANNEL_FLH => "FLH",
        sys::SPA_AUDIO_CHANNEL_FCH => "FCH",
        sys::SPA_AUDIO_CHANNEL_FRH => "FRH",
        _ => return format!("CH{id}"),
    };
    name.to_owned()
}

// ============================================================================
// PulseAudio Fallback Backend (pactl)
// ============================================================================

struct PulseBackend {
    backend: String,
}

impl PulseBackend {
    fn connect() -> Result<Self> {
        let info = pactl_json(&["info"])?;
        let server = info
            .get("server_name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("pactl_failed: info has no server_name"))?;
        let backend = if server.to_ascii_lowercase().contains("pipewire") {
            "pipewire-pulse"
        } else {
            "pulseaudio"
        };
        Ok(Self {
            backend: backend.to_owned(),
        })
    }

    fn snapshot(&mut self) -> Result<Snapshot> {
        let info = pactl_json(&["info"])?;
        let mut objects = Vec::new();
        let mut stream_targets = Vec::new();
        let mut monitors: BTreeMap<u32, u32> = BTreeMap::new();

        for (list, kind, class, default_key) in [
            ("sinks", Kind::Sink, "Audio/Sink", "default_sink_name"),
            (
                "sources",
                Kind::Source,
                "Audio/Source",
                "default_source_name",
            ),
            ("sink-inputs", Kind::Stream, "Stream/Output/Audio", ""),
            ("source-outputs", Kind::Stream, "Stream/Input/Audio", ""),
        ] {
            let entries = pactl_json(&["list", list])?;
            let entries = entries
                .as_array()
                .ok_or_else(|| anyhow!("pactl_failed: list {list} is not an array"))?;

            for entry in entries {
                let index = pulse_u64(entry.get("index"))
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| anyhow!("pactl_failed: object has no valid index"))?;

                if kind == Kind::Source {
                    if let Some(sink_idx) = pulse_u64(entry.get("monitor_of_sink"))
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|&i| i != u32::MAX)
                    {
                        monitors.insert(index, sink_idx);
                        continue;
                    }
                    if pulse_prop(entry, "media.class") == Some("Audio/Sink") {
                        continue;
                    }
                }

                let target = match list {
                    "sink-inputs" => pulse_u64(entry.get("sink")).map(|i| (Kind::Sink, i)),
                    "source-outputs" => pulse_u64(entry.get("source")).map(|i| (Kind::Source, i)),
                    _ => None,
                };
                if let Some((t_kind, t_idx)) =
                    target.and_then(|(k, i)| u32::try_from(i).ok().map(|i| (k, i)))
                {
                    stream_targets.push((objects.len(), t_kind, t_idx));
                }

                let serial =
                    pulse_u64(entry.get("properties").and_then(|p| p.get("object.serial")))
                        .unwrap_or(u64::from(index));
                let app = if kind == Kind::Stream {
                    pulse_prop(entry, "application.name").map(str::to_owned)
                } else {
                    None
                };
                let name = pulse_prop(entry, "node.name")
                    .or_else(|| entry.get("name").and_then(serde_json::Value::as_str))
                    .or_else(|| pulse_prop(entry, "media.name"))
                    .or(app.as_deref())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{list}-{index}"));
                let description = pulse_prop(entry, "node.description")
                    .or_else(|| entry.get("description").and_then(serde_json::Value::as_str))
                    .or(app.as_deref())
                    .unwrap_or(&name)
                    .to_owned();
                let native_id = pulse_u64(entry.get("properties").and_then(|p| p.get("object.id")))
                    .and_then(|n| u32::try_from(n).ok());
                let node = if self.backend == "pipewire-pulse" {
                    native_id.map(|id| NodeRef { id, serial })
                } else {
                    None
                };
                let volume = match entry.get("volume") {
                    Some(v) => Some(parse_pulse_volume(
                        v,
                        entry.get("channel_map").and_then(serde_json::Value::as_str),
                    )?),
                    None => None,
                };
                let is_default = !default_key.is_empty()
                    && info
                        .get(default_key)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|d| {
                            d == name
                                || entry
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|n| n == d)
                        });

                objects.push(AudioObject {
                    kind,
                    id: if kind == Kind::Stream {
                        format!("{list}:{name}@{serial}")
                    } else {
                        name.clone()
                    },
                    node,
                    index: Some(index),
                    name,
                    description,
                    app,
                    media_class: if kind == Kind::Stream {
                        class.to_owned()
                    } else {
                        pulse_prop(entry, "media.class").unwrap_or(class).to_owned()
                    },
                    volume,
                    mute: entry
                        .get("mute")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    is_default,
                    device_id: None,
                    profile_device: None,
                    targets: Vec::new(),
                });
            }
        }

        unique_device_ids(&mut objects);

        for (stream_idx, target_kind, target_index) in stream_targets {
            let (resolved_kind, resolved_index) = if target_kind == Kind::Source {
                monitors
                    .get(&target_index)
                    .map_or((target_kind, target_index), |&sink| (Kind::Sink, sink))
            } else {
                (target_kind, target_index)
            };
            let target_id = objects
                .iter()
                .find(|obj| obj.kind == resolved_kind && obj.index == Some(resolved_index))
                .map(|obj| obj.id.clone());
            if let (Some(target_id), Some(stream)) = (target_id, objects.get_mut(stream_idx))
                && !stream.targets.contains(&target_id)
            {
                stream.targets.push(target_id);
            }
        }

        Ok(Snapshot {
            backend: self.backend.clone(),
            objects,
        })
    }

    fn execute(&mut self, action: &Action) -> Result<()> {
        let snapshot = self.snapshot()?;
        match action {
            Action::Volume { object, linear } => {
                let current = pulse_verify(&snapshot, object)?;
                let index = current
                    .index
                    .ok_or_else(|| anyhow!("object '{}' has no Pulse index", current.id))?;
                let channels = current
                    .volume
                    .as_ref()
                    .ok_or_else(|| anyhow!("object '{}' has no writable volume", current.id))?
                    .channels
                    .len();
                validate_volume(linear, channels)?;
                let cmd = format!("set-{}-volume", pulse_kind(current));
                let idx_str = index.to_string();
                let values: Vec<String> = linear
                    .iter()
                    .map(|v| format!("{:.9}%", v.cbrt() * 100.0))
                    .collect();
                let mut args = vec![cmd.as_str(), idx_str.as_str()];
                args.extend(values.iter().map(String::as_str));
                pactl_run(&args)?;
            }
            Action::Mute { object, muted } => {
                let current = pulse_verify(&snapshot, object)?;
                let index = current
                    .index
                    .ok_or_else(|| anyhow!("object '{}' has no Pulse index", current.id))?;
                let cmd = format!("set-{}-mute", pulse_kind(current));
                let idx_str = index.to_string();
                pactl_run(&[&cmd, &idx_str, if *muted { "1" } else { "0" }])?;
            }
            Action::Default { object } => {
                let current = pulse_verify(&snapshot, object)?;
                if !current.is_policy_device() {
                    bail!("streams cannot be set as default devices");
                }
                let cmd = format!("set-default-{}", current.kind.as_str());
                pactl_run(&[&cmd, &current.name])?;
            }
            Action::Move { object, target } => {
                let current = pulse_verify(&snapshot, object)?;
                let current_target = pulse_verify(&snapshot, target)?;
                if current.kind != Kind::Stream {
                    bail!("only streams can be moved");
                }
                if !current_target.is_policy_device()
                    || current_target.kind != stream_target_kind(&current.media_class)
                {
                    bail!("stream and target directions do not match");
                }
                let stream_idx = current
                    .index
                    .ok_or_else(|| anyhow!("stream '{}' has no Pulse index", current.id))?;
                let target_idx = current_target
                    .index
                    .ok_or_else(|| anyhow!("target '{}' has no Pulse index", current_target.id))?;
                let cmd = if is_capture_stream(&current.media_class) {
                    "move-source-output"
                } else {
                    "move-sink-input"
                };
                let s_str = stream_idx.to_string();
                let t_str = target_idx.to_string();
                pactl_run(&[cmd, &s_str, &t_str])?;
            }
        }
        Ok(())
    }
}

fn pulse_verify<'a>(snapshot: &'a Snapshot, requested: &AudioObject) -> Result<&'a AudioObject> {
    snapshot
        .objects
        .iter()
        .find(|o| {
            o.id == requested.id
                && o.kind == requested.kind
                && o.index == requested.index
                && o.media_class == requested.media_class
                && o.node == requested.node
        })
        .ok_or_else(|| anyhow!("object disappeared or identity changed: {}", requested.id))
}

fn pulse_kind(object: &AudioObject) -> &'static str {
    match object.kind {
        Kind::Sink => "sink",
        Kind::Source => "source",
        Kind::Stream if is_capture_stream(&object.media_class) => "source-output",
        Kind::Stream => "sink-input",
    }
}

fn pulse_prop<'a>(object: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    object.get("properties")?.get(key)?.as_str()
}

fn pulse_u64(value: Option<&serde_json::Value>) -> Option<u64> {
    let value = value?;
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn parse_pulse_volume(value: &serde_json::Value, channel_map: Option<&str>) -> Result<Volume> {
    let map = value
        .as_object()
        .ok_or_else(|| anyhow!("pactl_failed: volume is not an object"))?;
    let names: Vec<String> = if let Some(order) = channel_map {
        order
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        map.keys().cloned().collect()
    };
    if names.is_empty() {
        bail!("pactl_failed: empty volume channel map");
    }
    let values: Vec<f64> = names
        .iter()
        .map(|name| {
            let raw = pulse_u64(map.get(name).and_then(|v| v.get("value")))
                .ok_or_else(|| anyhow!("pactl_failed: missing channel volume {name}"))?;
            Ok((raw as f64 / 65536.0).powi(3))
        })
        .collect::<Result<_>>()?;
    Ok(Volume::from_linear(&values, &names))
}

fn pactl_json(args: &[&str]) -> Result<serde_json::Value> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.push("-f");
    full.push("json");
    full.extend_from_slice(args);
    serde_json::from_slice(&pactl_run(&full)?).context("pactl_failed: invalid JSON")
}

fn pactl_run(args: &[&str]) -> Result<Vec<u8>> {
    let mut child = ProcessCommand::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            anyhow!(
                "{}: {e}",
                if e.kind() == io::ErrorKind::NotFound {
                    "pactl_missing"
                } else {
                    "pactl_failed"
                }
            )
        })?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("pactl_failed: missing stdout pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("pactl_failed: missing stderr pipe"))?;
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).map(|_| buf)
    });

    let deadline = Instant::now() + PACTL_TIMEOUT;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("pactl_failed: waiting for process")?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "pactl_failed: command timed out after {} seconds",
                PACTL_TIMEOUT.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(10));
    };

    let stdout = out_thread
        .join()
        .map_err(|_| anyhow!("pactl_failed: stdout reader panicked"))??;
    let stderr = err_thread
        .join()
        .map_err(|_| anyhow!("pactl_failed: stderr reader panicked"))??;
    if !status.success() {
        bail!(
            "pactl_failed: {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok(stdout)
}

// ============================================================================
// Typed CLI Parsing, Selectors, Volume Math & JSON Envelopes
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct GlobalOpts {
    json: bool,
    backend: BackendMode,
    target: Option<Kind>,
}

impl Default for GlobalOpts {
    fn default() -> Self {
        Self {
            json: false,
            backend: BackendMode::Auto,
            target: None,
        }
    }
}

#[derive(Debug, Clone)]
enum ChannelSelector {
    Index(usize),
    Name(String),
}

impl ChannelSelector {
    fn parse(raw: &str) -> Result<Self, AppError> {
        if raw.is_empty() {
            return Err(AppError::usage("--channel cannot be empty"));
        }
        if let Ok(index) = raw.parse::<usize>() {
            Ok(Self::Index(index))
        } else {
            Ok(Self::Name(raw.to_owned()))
        }
    }

    fn resolve(&self, volume: &Volume) -> Result<usize, AppError> {
        match self {
            Self::Index(idx) => {
                if *idx < volume.channels.len() {
                    Ok(*idx)
                } else {
                    Err(AppError::usage(format!(
                        "channel index {idx} out of range (0..{})",
                        volume.channels.len()
                    )))
                }
            }
            Self::Name(name) => {
                let wanted = name.to_ascii_lowercase();
                volume
                    .channels
                    .iter()
                    .position(|c| c.name.to_ascii_lowercase() == wanted)
                    .ok_or_else(|| {
                        let available: Vec<&str> =
                            volume.channels.iter().map(|c| c.name.as_str()).collect();
                        AppError::usage(format!(
                            "channel '{name}' not found (available: {})",
                            available.join(", ")
                        ))
                    })
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum VolumeSpec {
    Linear(f64),
}

#[derive(Debug, Clone, Copy)]
enum VolumeStep {
    Percent(f64),
    Linear(f64),
    Db(f64),
}

#[derive(Debug, Clone, Copy)]
enum StepDir {
    Inc,
    Dec,
}

#[derive(Debug, Clone, Copy)]
enum MuteMode {
    On,
    Off,
    Toggle,
}

#[derive(Debug)]
enum Command {
    Tui,
    Help,
    Version,
    List {
        selector: Option<String>,
    },
    Get {
        selector: String,
    },
    SetVolume {
        selector: String,
        value: VolumeSpec,
        channel: Option<ChannelSelector>,
    },
    StepVolume {
        selector: String,
        delta: VolumeStep,
        direction: StepDir,
        channel: Option<ChannelSelector>,
    },
    Mute {
        selector: String,
        mode: MuteMode,
    },
    Default {
        selector: Option<String>,
    },
    Move {
        stream: String,
        device: String,
    },
}

fn parse_volume_absolute(raw: &str) -> Result<VolumeSpec, AppError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("-infdb") {
        return Ok(VolumeSpec::Linear(0.0));
    }
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_str
            .parse()
            .map_err(|_| AppError::usage(format!("invalid percent volume '{raw}'")))?;
        if !pct.is_finite() || !(0.0..=MAX_VOLUME_PERCENT).contains(&pct) {
            return Err(AppError::usage(format!(
                "percent volume '{raw}' out of range (0..={MAX_VOLUME_PERCENT}%)"
            )));
        }
        return Ok(VolumeSpec::Linear(percent_to_linear(pct)));
    }
    if let Some(db_str) = strip_suffix_ascii_case(trimmed, "db") {
        let db: f64 = db_str
            .parse()
            .map_err(|_| AppError::usage(format!("invalid dB volume '{raw}'")))?;
        if db.is_nan() || db.is_infinite() {
            return Err(AppError::usage(format!("invalid dB volume '{raw}'")));
        }
        let linear = 10f64.powf(db / 20.0);
        if !linear.is_finite() || linear > MAX_VOLUME_LINEAR {
            return Err(AppError::usage(format!(
                "dB volume '{raw}' exceeds maximum {MAX_VOLUME_PERCENT}%"
            )));
        }
        return Ok(VolumeSpec::Linear(linear.max(0.0)));
    }
    let linear: f64 = trimmed
        .parse()
        .map_err(|_| AppError::usage(format!("invalid volume '{raw}'")))?;
    if !linear.is_finite() || !(0.0..=MAX_VOLUME_LINEAR).contains(&linear) {
        return Err(AppError::usage(format!(
            "linear volume '{raw}' out of range (0..={MAX_VOLUME_LINEAR})"
        )));
    }
    Ok(VolumeSpec::Linear(linear))
}

fn strip_suffix_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let tail = s.get(split..)?;
    if tail.eq_ignore_ascii_case(suffix) {
        s.get(..split)
    } else {
        None
    }
}

fn parse_volume_step(raw: &str) -> Result<VolumeStep, AppError> {
    let trimmed = raw.trim();
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_str
            .parse()
            .map_err(|_| AppError::usage(format!("invalid percent step '{raw}'")))?;
        if !pct.is_finite() {
            return Err(AppError::usage(format!("invalid percent step '{raw}'")));
        }
        return Ok(VolumeStep::Percent(pct));
    }
    if let Some(db_str) = strip_suffix_ascii_case(trimmed, "db") {
        let db: f64 = db_str
            .parse()
            .map_err(|_| AppError::usage(format!("invalid dB step '{raw}'")))?;
        if !db.is_finite() {
            return Err(AppError::usage(format!("invalid dB step '{raw}'")));
        }
        return Ok(VolumeStep::Db(db));
    }
    let linear: f64 = trimmed
        .parse()
        .map_err(|_| AppError::usage(format!("invalid volume step '{raw}'")))?;
    if !linear.is_finite() {
        return Err(AppError::usage(format!("invalid volume step '{raw}'")));
    }
    Ok(VolumeStep::Linear(linear))
}

fn apply_step_channel(current_linear: f64, step: VolumeStep, dir: StepDir) -> f64 {
    let sign = match dir {
        StepDir::Inc => 1.0,
        StepDir::Dec => -1.0,
    };
    let next = match step {
        VolumeStep::Percent(delta_pct) => {
            let current_pct = current_linear.max(0.0).cbrt() * 100.0;
            let next_pct = (current_pct + sign * delta_pct).clamp(0.0, MAX_VOLUME_PERCENT);
            percent_to_linear(next_pct)
        }
        VolumeStep::Linear(delta_lin) => {
            (current_linear + sign * delta_lin).clamp(0.0, MAX_VOLUME_LINEAR)
        }
        VolumeStep::Db(delta_db) => {
            let signed_db = sign * delta_db;
            if current_linear <= 0.0 {
                if signed_db > 0.0 {
                    // Lift from silence to a tiny audible floor scaled by dB step.
                    let lifted = 10f64.powf((-60.0 + signed_db) / 20.0);
                    if lifted.is_finite() {
                        lifted.clamp(0.0, MAX_VOLUME_LINEAR)
                    } else {
                        MAX_VOLUME_LINEAR
                    }
                } else {
                    0.0
                }
            } else {
                let factor = 10f64.powf(signed_db / 20.0);
                if !factor.is_finite() {
                    if signed_db > 0.0 {
                        MAX_VOLUME_LINEAR
                    } else {
                        0.0
                    }
                } else {
                    (current_linear * factor).clamp(0.0, MAX_VOLUME_LINEAR)
                }
            }
        }
    };
    if next.is_finite() {
        next.clamp(0.0, MAX_VOLUME_LINEAR)
    } else {
        0.0
    }
}

fn parse_cli(args: &[String]) -> Result<(GlobalOpts, Command), AppError> {
    let mut opts = GlobalOpts::default();
    let mut help = false;
    let mut version = false;

    // Single pass: split global flags (only before `--`), while preserving
    // command-specific flags (`--channel`, `--by`, `--off`, `--toggle`) and
    // positional tokens (including everything after `--` verbatim).
    #[derive(Debug)]
    enum Token {
        Positional(String),
        CmdFlag(String),
    }

    let mut tokens: Vec<Token> = Vec::new();
    let mut after_sep = false;
    let mut iter = args.iter().peekable();

    while let Some(arg) = iter.next() {
        if after_sep {
            tokens.push(Token::Positional(arg.clone()));
            continue;
        }
        if arg == "--" {
            after_sep = true;
            continue;
        }
        match arg.as_str() {
            "--json" => opts.json = true,
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--backend" => {
                let val = iter.next().ok_or_else(|| {
                    AppError::usage("--backend requires a value (auto|native|pulse)")
                })?;
                opts.backend = BackendMode::parse(val).ok_or_else(|| {
                    AppError::usage(format!(
                        "invalid --backend '{val}' (expected auto|native|pulse)"
                    ))
                })?;
            }
            "--target" => {
                let val = iter.next().ok_or_else(|| {
                    AppError::usage("--target requires a value (sink|source|stream)")
                })?;
                opts.target = Some(Kind::parse(val).ok_or_else(|| {
                    AppError::usage(format!(
                        "invalid --target '{val}' (expected sink|source|stream)"
                    ))
                })?);
            }
            s if s.strip_prefix("--backend=").is_some() => {
                let val = s.strip_prefix("--backend=").unwrap_or("");
                opts.backend = BackendMode::parse(val).ok_or_else(|| {
                    AppError::usage(format!(
                        "invalid --backend '{val}' (expected auto|native|pulse)"
                    ))
                })?;
            }
            s if s.strip_prefix("--target=").is_some() => {
                let val = s.strip_prefix("--target=").unwrap_or("");
                opts.target = Some(Kind::parse(val).ok_or_else(|| {
                    AppError::usage(format!(
                        "invalid --target '{val}' (expected sink|source|stream)"
                    ))
                })?);
            }
            "--channel" | "--by" | "--off" | "--toggle" => {
                tokens.push(Token::CmdFlag(arg.clone()));
            }
            s if s.starts_with("--channel=") || s.starts_with("--by=") => {
                tokens.push(Token::CmdFlag(arg.clone()));
            }
            s if s.starts_with("--") => {
                return Err(AppError::usage(format!("unknown flag '{s}'")));
            }
            s if s.starts_with('-') && s.len() > 1 && !looks_like_numeric_value(s) => {
                return Err(AppError::usage(format!("unknown flag '{s}'")));
            }
            _ => tokens.push(Token::Positional(arg.clone())),
        }
    }

    if help {
        return Ok((opts, Command::Help));
    }
    if version {
        return Ok((opts, Command::Version));
    }

    let mut tok = tokens.into_iter().peekable();
    let Some(first) = tok.next() else {
        return Ok((opts, Command::Tui));
    };
    let cmd_name = match first {
        Token::Positional(s) => s,
        Token::CmdFlag(f) => {
            return Err(AppError::usage(format!(
                "flag '{f}' cannot be used without a command"
            )));
        }
    };

    let expect_no_more =
        |rest: &mut std::iter::Peekable<std::vec::IntoIter<Token>>| -> Result<(), AppError> {
            if let Some(extra) = rest.next() {
                let label = match extra {
                    Token::Positional(s) | Token::CmdFlag(s) => s,
                };
                return Err(AppError::usage(format!("unexpected argument '{label}'")));
            }
            Ok(())
        };

    let next_pos = |rest: &mut std::iter::Peekable<std::vec::IntoIter<Token>>,
                    what: &str|
     -> Result<String, AppError> {
        match rest.next() {
            Some(Token::Positional(s)) => Ok(s),
            Some(Token::CmdFlag(f)) => {
                Err(AppError::usage(format!("expected {what}, got flag '{f}'")))
            }
            None => Err(AppError::usage(format!(
                "missing required argument: {what}"
            ))),
        }
    };

    let command = match cmd_name.as_str() {
        "list" => {
            let selector = match tok.next() {
                None => None,
                Some(Token::Positional(s)) => Some(s),
                Some(Token::CmdFlag(f)) => {
                    return Err(AppError::usage(format!("unexpected flag '{f}' for list")));
                }
            };
            expect_no_more(&mut tok)?;
            Command::List { selector }
        }
        "get" => {
            let selector = next_pos(&mut tok, "SELECTOR")?;
            expect_no_more(&mut tok)?;
            Command::Get { selector }
        }
        "set" => {
            let mut pos = Vec::new();
            let mut channel = None;
            while let Some(item) = tok.next() {
                match item {
                    Token::Positional(s) => pos.push(s),
                    Token::CmdFlag(f) if f == "--channel" => {
                        let val = next_pos(&mut tok, "CHANNEL")?;
                        channel = Some(ChannelSelector::parse(&val)?);
                    }
                    Token::CmdFlag(f) if f.strip_prefix("--channel=").is_some() => {
                        let val = f.strip_prefix("--channel=").unwrap_or("");
                        channel = Some(ChannelSelector::parse(val)?);
                    }
                    Token::CmdFlag(f) => {
                        return Err(AppError::usage(format!("unexpected flag '{f}' for set")));
                    }
                }
            }
            let mut pos_it = pos.into_iter();
            let selector = pos_it
                .next()
                .ok_or_else(|| AppError::usage("set requires SELECTOR volume VALUE"))?;
            let prop = pos_it
                .next()
                .ok_or_else(|| AppError::usage("set requires 'volume VALUE'"))?;
            if prop != "volume" {
                return Err(AppError::usage(format!(
                    "unsupported set property '{prop}' (expected 'volume')"
                )));
            }
            let raw_val = pos_it
                .next()
                .ok_or_else(|| AppError::usage("set volume requires VALUE"))?;
            if let Some(extra) = pos_it.next() {
                return Err(AppError::usage(format!("unexpected argument '{extra}'")));
            }
            let value = parse_volume_absolute(&raw_val)?;
            Command::SetVolume {
                selector,
                value,
                channel,
            }
        }
        "inc" | "dec" => {
            let direction = if cmd_name == "inc" {
                StepDir::Inc
            } else {
                StepDir::Dec
            };
            let mut pos = Vec::new();
            let mut delta = VolumeStep::Percent(5.0);
            let mut channel = None;
            while let Some(item) = tok.next() {
                match item {
                    Token::Positional(s) => pos.push(s),
                    Token::CmdFlag(f) if f == "--by" => {
                        let val = next_pos(&mut tok, "VALUE")?;
                        delta = parse_volume_step(&val)?;
                    }
                    Token::CmdFlag(f) if f.strip_prefix("--by=").is_some() => {
                        let val = f.strip_prefix("--by=").unwrap_or("");
                        delta = parse_volume_step(val)?;
                    }
                    Token::CmdFlag(f) if f == "--channel" => {
                        let val = next_pos(&mut tok, "CHANNEL")?;
                        channel = Some(ChannelSelector::parse(&val)?);
                    }
                    Token::CmdFlag(f) if f.strip_prefix("--channel=").is_some() => {
                        let val = f.strip_prefix("--channel=").unwrap_or("");
                        channel = Some(ChannelSelector::parse(val)?);
                    }
                    Token::CmdFlag(f) => {
                        return Err(AppError::usage(format!(
                            "unexpected flag '{f}' for {cmd_name}"
                        )));
                    }
                }
            }
            let mut pos_it = pos.into_iter();
            let selector = pos_it
                .next()
                .ok_or_else(|| AppError::usage(format!("{cmd_name} requires SELECTOR")))?;
            if let Some(extra) = pos_it.next() {
                return Err(AppError::usage(format!("unexpected argument '{extra}'")));
            }
            Command::StepVolume {
                selector,
                delta,
                direction,
                channel,
            }
        }
        "mute" => {
            let mut pos = Vec::new();
            let mut mode = MuteMode::On;
            let mut mode_set = false;
            for item in tok {
                match item {
                    Token::Positional(s) => pos.push(s),
                    Token::CmdFlag(f) if f == "--off" => {
                        if mode_set {
                            return Err(AppError::usage("cannot combine --off and --toggle"));
                        }
                        mode = MuteMode::Off;
                        mode_set = true;
                    }
                    Token::CmdFlag(f) if f == "--toggle" => {
                        if mode_set {
                            return Err(AppError::usage("cannot combine --off and --toggle"));
                        }
                        mode = MuteMode::Toggle;
                        mode_set = true;
                    }
                    Token::CmdFlag(f) => {
                        return Err(AppError::usage(format!("unexpected flag '{f}' for mute")));
                    }
                }
            }
            let mut pos_it = pos.into_iter();
            let selector = pos_it
                .next()
                .ok_or_else(|| AppError::usage("mute requires SELECTOR"))?;
            if let Some(extra) = pos_it.next() {
                return Err(AppError::usage(format!("unexpected argument '{extra}'")));
            }
            Command::Mute { selector, mode }
        }
        "toggle" => {
            let selector = next_pos(&mut tok, "SELECTOR")?;
            expect_no_more(&mut tok)?;
            Command::Mute {
                selector,
                mode: MuteMode::Toggle,
            }
        }
        "default" => {
            let selector = match tok.next() {
                None => None,
                Some(Token::Positional(s)) => Some(s),
                Some(Token::CmdFlag(f)) => {
                    return Err(AppError::usage(format!(
                        "unexpected flag '{f}' for default"
                    )));
                }
            };
            expect_no_more(&mut tok)?;
            Command::Default { selector }
        }
        "move" => {
            let stream = next_pos(&mut tok, "STREAM_SELECTOR")?;
            let device = next_pos(&mut tok, "DEVICE_SELECTOR")?;
            expect_no_more(&mut tok)?;
            Command::Move { stream, device }
        }
        other => {
            return Err(AppError::usage(format!(
                "unknown command '{other}' (run 'bpm --help' for usage)"
            )));
        }
    };

    Ok((opts, command))
}

fn looks_like_numeric_value(s: &str) -> bool {
    if s.eq_ignore_ascii_case("-infdb") {
        return true;
    }
    let body = s.strip_prefix('-').unwrap_or(s);
    body.chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '.')
}

enum SelectorKind {
    Default,
    Id(String),
    NameGlob(Pattern),
    AppGlob(Pattern),
    Literal(String),
}

struct ParsedSelector {
    target: Option<Kind>,
    kind: SelectorKind,
}

fn parse_selector(raw: &str, global_target: Option<Kind>) -> Result<ParsedSelector, AppError> {
    if raw.is_empty() {
        return Err(AppError::usage("selector cannot be empty"));
    }
    let (prefix_target, rest) = if let Some(r) = raw.strip_prefix("sink:") {
        (Some(Kind::Sink), r)
    } else if let Some(r) = raw.strip_prefix("source:") {
        (Some(Kind::Source), r)
    } else if let Some(r) = raw.strip_prefix("stream:") {
        (Some(Kind::Stream), r)
    } else {
        (None, raw)
    };

    let target = match (prefix_target, global_target) {
        (Some(a), Some(b)) if a != b => {
            return Err(AppError::usage(format!(
                "selector target '{}:' conflicts with --target {}",
                a.as_str(),
                b.as_str()
            )));
        }
        (Some(a), _) => Some(a),
        (None, b) => b,
    };

    let kind = if rest == "@default" {
        if target == Some(Kind::Stream) {
            return Err(AppError::usage("@default cannot target streams"));
        }
        SelectorKind::Default
    } else if let Some(id) = rest.strip_prefix("id:") {
        if id.is_empty() {
            return Err(AppError::usage("id: selector cannot be empty"));
        }
        SelectorKind::Id(id.to_owned())
    } else if let Some(pat) = rest.strip_prefix("name:") {
        let compiled = Pattern::new(pat)
            .map_err(|e| AppError::usage(format!("invalid name glob '{pat}': {e}")))?;
        SelectorKind::NameGlob(compiled)
    } else if let Some(pat) = rest.strip_prefix("app:") {
        if let Some(t) = target
            && t != Kind::Stream
        {
            return Err(AppError::usage("app: selector matches streams only"));
        }
        let compiled = Pattern::new(pat)
            .map_err(|e| AppError::usage(format!("invalid app glob '{pat}': {e}")))?;
        SelectorKind::AppGlob(compiled)
    } else {
        SelectorKind::Literal(rest.to_owned())
    };

    let final_target = match &kind {
        SelectorKind::AppGlob(_) => Some(Kind::Stream),
        SelectorKind::Default => Some(target.unwrap_or(Kind::Sink)),
        _ => target,
    };

    Ok(ParsedSelector {
        target: final_target,
        kind,
    })
}

fn select_all<'a>(
    snapshot: &'a Snapshot,
    raw: &str,
    global_target: Option<Kind>,
) -> Result<Vec<&'a AudioObject>, AppError> {
    let parsed = parse_selector(raw, global_target)?;
    let pool: Vec<&AudioObject> = snapshot
        .objects
        .iter()
        .filter(|o| parsed.target.is_none_or(|t| o.kind == t))
        .collect();

    let glob_opts = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    };

    let matched: Vec<&AudioObject> = match &parsed.kind {
        SelectorKind::Default => pool.into_iter().filter(|o| o.is_default).collect(),
        SelectorKind::Id(id) => pool.into_iter().filter(|o| o.id == *id).collect(),
        SelectorKind::NameGlob(pat) => pool
            .into_iter()
            .filter(|o| pat.matches_with(&o.name, glob_opts) || pat.matches_with(&o.id, glob_opts))
            .collect(),
        SelectorKind::AppGlob(pat) => pool
            .into_iter()
            .filter(|o| {
                o.app
                    .as_deref()
                    .is_some_and(|app| pat.matches_with(app, glob_opts))
            })
            .collect(),
        SelectorKind::Literal(lit) => {
            let exact_id: Vec<&AudioObject> =
                pool.iter().copied().filter(|o| o.id == *lit).collect();
            if !exact_id.is_empty() {
                exact_id
            } else {
                let exact_name: Vec<&AudioObject> =
                    pool.iter().copied().filter(|o| o.name == *lit).collect();
                if !exact_name.is_empty() {
                    exact_name
                } else {
                    let needle = lit.to_ascii_lowercase();
                    pool.into_iter()
                        .filter(|o| {
                            o.id.to_ascii_lowercase().contains(&needle)
                                || o.name.to_ascii_lowercase().contains(&needle)
                                || o.description.to_ascii_lowercase().contains(&needle)
                                || o.app
                                    .as_deref()
                                    .is_some_and(|a| a.to_ascii_lowercase().contains(&needle))
                        })
                        .collect()
                }
            }
        }
    };

    Ok(matched)
}

fn select_one<'a>(
    snapshot: &'a Snapshot,
    raw: &str,
    global_target: Option<Kind>,
) -> Result<&'a AudioObject, AppError> {
    let matches = select_all(snapshot, raw, global_target)?;
    match matches.as_slice() {
        [] => Err(AppError::not_found(format!(
            "no audio object matched selector '{raw}'"
        ))),
        [single] => Ok(*single),
        many => Err(AppError::ambiguous(
            raw,
            many.iter().map(|o| o.id.clone()).collect(),
        )),
    }
}

#[derive(Serialize)]
struct ObjectsEnvelope<'a> {
    schema_version: u8,
    backend: &'a str,
    objects: Vec<&'a AudioObject>,
}

#[derive(Serialize)]
struct ObjectEnvelope<'a> {
    schema_version: u8,
    backend: &'a str,
    object: &'a AudioObject,
}

#[derive(Serialize)]
struct DefaultsEnvelope<'a> {
    schema_version: u8,
    backend: &'a str,
    default_sink: Option<&'a AudioObject>,
    default_source: Option<&'a AudioObject>,
}

#[derive(Serialize)]
struct MoveEnvelope<'a> {
    schema_version: u8,
    backend: &'a str,
    stream: &'a AudioObject,
    target: &'a AudioObject,
}

fn print_json<T: Serialize>(value: &T) -> Result<(), AppError> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)
        .and_then(|()| writeln!(out).map_err(serde_json::Error::io))
        .map_err(|e| AppError::runtime("io_error", format!("writing JSON output: {e}")))
}

fn print_object_line(object: &AudioObject) {
    let vol = object
        .volume
        .as_ref()
        .map(|v| format!("{:.0}%", v.percent))
        .unwrap_or_else(|| "n/a".to_owned());
    let mute = if object.mute { " [MUTED]" } else { "" };
    let def = if object.is_default { " *" } else { "" };
    println!(
        "{:<6} {:<36} {:>5}{}{}\t{}",
        object.kind.as_str(),
        object.id,
        vol,
        mute,
        def,
        object.display_label()
    );
}

fn run_cli_command(
    opts: GlobalOpts,
    command: Command,
    backend_name_out: &mut Option<String>,
) -> Result<(), AppError> {
    match command {
        Command::Help => {
            print_help();
            return Ok(());
        }
        Command::Version => {
            println!("bpm {VERSION}");
            return Ok(());
        }
        Command::Tui => {
            return run_tui(opts.backend);
        }
        _ => {}
    }

    let mut backend = Backend::connect(opts.backend).map_err(AppError::from_backend)?;
    *backend_name_out = Some(backend.name().to_owned());
    let snapshot = backend.snapshot().map_err(AppError::from_backend)?;

    match command {
        Command::List { selector } => {
            let objects: Vec<&AudioObject> = if let Some(sel) = selector {
                select_all(&snapshot, &sel, opts.target)?
            } else {
                snapshot
                    .objects
                    .iter()
                    .filter(|o| opts.target.is_none_or(|t| o.kind == t))
                    .collect()
            };
            if opts.json {
                print_json(&ObjectsEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &snapshot.backend,
                    objects,
                })?;
            } else {
                for obj in objects {
                    print_object_line(obj);
                }
            }
        }
        Command::Get { selector } => {
            let obj = select_one(&snapshot, &selector, opts.target)?;
            if opts.json {
                print_json(&ObjectsEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &snapshot.backend,
                    objects: vec![obj],
                })?;
            } else {
                print_object_line(obj);
            }
        }
        Command::SetVolume {
            selector,
            value,
            channel,
        } => {
            let obj = select_one(&snapshot, &selector, opts.target)?.clone();
            let vol = obj.volume.as_ref().ok_or_else(|| {
                AppError::runtime("write_failed", "object has no writable volume")
            })?;
            let VolumeSpec::Linear(target_linear) = value;
            let mut gains = vol.channel_gains();
            if let Some(ch_sel) = channel {
                let idx = ch_sel.resolve(vol)?;
                if let Some(slot) = gains.get_mut(idx) {
                    *slot = target_linear;
                }
            } else {
                gains.fill(target_linear);
            }
            backend
                .execute(&Action::Volume {
                    object: obj.clone(),
                    linear: gains,
                })
                .map_err(AppError::from_backend)?;
            let updated = backend.snapshot().map_err(AppError::from_backend)?;
            let refreshed = updated
                .objects
                .iter()
                .find(|o| o.id == obj.id)
                .unwrap_or(&obj);
            if opts.json {
                print_json(&ObjectEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &updated.backend,
                    object: refreshed,
                })?;
            } else {
                print_object_line(refreshed);
            }
        }
        Command::StepVolume {
            selector,
            delta,
            direction,
            channel,
        } => {
            let obj = select_one(&snapshot, &selector, opts.target)?.clone();
            let vol = obj.volume.as_ref().ok_or_else(|| {
                AppError::runtime("write_failed", "object has no writable volume")
            })?;
            let mut gains = vol.channel_gains();
            if let Some(ch_sel) = channel {
                let idx = ch_sel.resolve(vol)?;
                if let Some(slot) = gains.get_mut(idx) {
                    *slot = apply_step_channel(*slot, delta, direction);
                }
            } else {
                for slot in &mut gains {
                    *slot = apply_step_channel(*slot, delta, direction);
                }
            }
            backend
                .execute(&Action::Volume {
                    object: obj.clone(),
                    linear: gains,
                })
                .map_err(AppError::from_backend)?;
            let updated = backend.snapshot().map_err(AppError::from_backend)?;
            let refreshed = updated
                .objects
                .iter()
                .find(|o| o.id == obj.id)
                .unwrap_or(&obj);
            if opts.json {
                print_json(&ObjectEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &updated.backend,
                    object: refreshed,
                })?;
            } else {
                print_object_line(refreshed);
            }
        }
        Command::Mute { selector, mode } => {
            let obj = select_one(&snapshot, &selector, opts.target)?.clone();
            let muted = match mode {
                MuteMode::On => true,
                MuteMode::Off => false,
                MuteMode::Toggle => !obj.mute,
            };
            backend
                .execute(&Action::Mute {
                    object: obj.clone(),
                    muted,
                })
                .map_err(AppError::from_backend)?;
            let updated = backend.snapshot().map_err(AppError::from_backend)?;
            let refreshed = updated
                .objects
                .iter()
                .find(|o| o.id == obj.id)
                .unwrap_or(&obj);
            if opts.json {
                print_json(&ObjectEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &updated.backend,
                    object: refreshed,
                })?;
            } else {
                print_object_line(refreshed);
            }
        }
        Command::Default { selector } => {
            if let Some(sel) = selector {
                let obj = select_one(&snapshot, &sel, opts.target)?.clone();
                if !obj.is_policy_device() {
                    return Err(AppError::usage("default requires a sink or source"));
                }
                backend
                    .execute(&Action::Default {
                        object: obj.clone(),
                    })
                    .map_err(AppError::from_backend)?;
                let updated = backend.snapshot().map_err(AppError::from_backend)?;
                let refreshed = updated
                    .objects
                    .iter()
                    .find(|o| o.id == obj.id)
                    .unwrap_or(&obj);
                if opts.json {
                    print_json(&ObjectEnvelope {
                        schema_version: SCHEMA_VERSION,
                        backend: &updated.backend,
                        object: refreshed,
                    })?;
                } else {
                    print_object_line(refreshed);
                }
            } else {
                let default_sink = snapshot
                    .objects
                    .iter()
                    .find(|o| o.kind == Kind::Sink && o.is_default);
                let default_source = snapshot
                    .objects
                    .iter()
                    .find(|o| o.kind == Kind::Source && o.is_default);
                if opts.json {
                    print_json(&DefaultsEnvelope {
                        schema_version: SCHEMA_VERSION,
                        backend: &snapshot.backend,
                        default_sink: if opts.target == Some(Kind::Source) {
                            None
                        } else {
                            default_sink
                        },
                        default_source: if opts.target == Some(Kind::Sink) {
                            None
                        } else {
                            default_source
                        },
                    })?;
                } else {
                    if opts.target != Some(Kind::Source)
                        && let Some(sink) = default_sink
                    {
                        print_object_line(sink);
                    }
                    if opts.target != Some(Kind::Sink)
                        && let Some(source) = default_source
                    {
                        print_object_line(source);
                    }
                }
            }
        }
        Command::Move { stream, device } => {
            let stream_obj = select_one(&snapshot, &stream, Some(Kind::Stream))?.clone();
            let expected_kind = stream_target_kind(&stream_obj.media_class);
            let device_obj = select_one(&snapshot, &device, Some(expected_kind))?.clone();
            backend
                .execute(&Action::Move {
                    object: stream_obj.clone(),
                    target: Box::new(device_obj.clone()),
                })
                .map_err(AppError::from_backend)?;
            let updated = backend.snapshot().map_err(AppError::from_backend)?;
            let refreshed_stream = updated
                .objects
                .iter()
                .find(|o| o.id == stream_obj.id)
                .unwrap_or(&stream_obj);
            let refreshed_target = updated
                .objects
                .iter()
                .find(|o| o.id == device_obj.id)
                .unwrap_or(&device_obj);
            if opts.json {
                print_json(&MoveEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: &updated.backend,
                    stream: refreshed_stream,
                    target: refreshed_target,
                })?;
            } else {
                println!("moved {} -> {}", refreshed_stream.id, refreshed_target.id);
            }
        }
        Command::Tui | Command::Help | Command::Version => {}
    }

    Ok(())
}

fn print_help() {
    println!(
        "\
bpm {VERSION} — keyboard-only PipeWire/PulseAudio terminal mixer & JSON CLI

USAGE:
  bpm [GLOBAL FLAGS] [COMMAND [ARGS]]

GLOBAL FLAGS:
  --json                         Output structured JSON (schema_version = 1)
  --backend auto|native|pulse    Select audio backend (default: auto)
  --target sink|source|stream    Restrict selector target kind
  -h, --help                     Show this help message
  -V, --version                  Show version

COMMANDS (no command launches TUI):
  list [SELECTOR]                List matching sinks, sources, and streams
  get SELECTOR                   Get a single matching object
  set SELECTOR volume VALUE [--channel NAME|INDEX]
  inc SELECTOR [--by VALUE] [--channel NAME|INDEX]   (default: 5%)
  dec SELECTOR [--by VALUE] [--channel NAME|INDEX]   (default: 5%)
  mute SELECTOR [--off|--toggle] Mute, unmute, or toggle mute
  toggle SELECTOR                Toggle mute
  default [SELECTOR]             Show or set default sink/source
  move STREAM_SELECTOR DEVICE_SELECTOR

SELECTORS:
  [sink:|source:|stream:]@default | id:ID | name:GLOB | app:GLOB | LITERAL

VOLUME VALUES:
  0..150%  |  0..3.375 (linear)  |  <n>dB / -infdB"
    );
}

// ============================================================================
// External Theme Loader (themes/gruvbox.default.theme -> ANSI Fallback)
// ============================================================================

#[derive(Deserialize)]
struct ThemeFile {
    background: Option<String>,
    foreground: Option<String>,
    border: Option<String>,
    muted: Option<String>,
    accent: Option<String>,
    success: Option<String>,
    error: Option<String>,
    hint: Option<String>,
}

#[derive(Clone, Copy)]
struct Theme {
    bg: Color,
    fg: Color,
    border: Color,
    muted: Color,
    accent: Color,
    success: Color,
    error: Color,
    hint: Color,
}

impl Theme {
    fn ansi() -> Self {
        Self {
            bg: Color::Reset,
            fg: Color::Reset,
            border: Color::DarkGray,
            muted: Color::DarkGray,
            accent: Color::Yellow,
            success: Color::Green,
            error: Color::Red,
            hint: Color::Cyan,
        }
    }

    fn load() -> Self {
        for path in theme_search_paths() {
            if let Ok(content) = fs::read_to_string(&path)
                && let Ok(parsed) = toml::from_str::<ThemeFile>(&content)
            {
                return Self::from_file(parsed);
            }
        }
        Self::ansi()
    }

    fn from_file(file: ThemeFile) -> Self {
        let base = Self::ansi();
        Self {
            bg: file
                .background
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.bg),
            fg: file
                .foreground
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.fg),
            border: file
                .border
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.border),
            muted: file
                .muted
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.muted),
            accent: file
                .accent
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.accent),
            success: file
                .success
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.success),
            error: file
                .error
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.error),
            hint: file
                .hint
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(base.hint),
        }
    }
}

fn parse_hex_color(raw: &str) -> Option<Color> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(hex.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(hex.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(hex.get(4..6)?, 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

fn collect_default_themes_in(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.join("gruvbox.default.theme"));
    if let Ok(entries) = fs::read_dir(dir) {
        let mut extras: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".default.theme") && n != "gruvbox.default.theme")
            })
            .collect();
        extras.sort();
        out.extend(extras);
    }
}

fn theme_search_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && Path::new(&xdg).is_absolute()
    {
        collect_default_themes_in(&PathBuf::from(xdg).join("bpm").join("themes"), &mut paths);
    } else if let Ok(home) = env::var("HOME") {
        collect_default_themes_in(
            &PathBuf::from(home)
                .join(".config")
                .join("bpm")
                .join("themes"),
            &mut paths,
        );
    }
    collect_default_themes_in(Path::new("themes"), &mut paths);
    if let Ok(exe) = env::current_exe()
        && let Some(share_dir) = exe
            .parent()
            .and_then(Path::parent)
            .map(|p| p.join("share").join("bpm").join("themes"))
    {
        collect_default_themes_in(&share_dir, &mut paths);
    }
    paths
}

// ============================================================================
// Keyboard-Only TUI (pulsemixer-identical layout & controls)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Outputs,
    Inputs,
}

impl Tab {
    fn toggle(self) -> Self {
        match self {
            Self::Outputs => Self::Inputs,
            Self::Inputs => Self::Outputs,
        }
    }
}

#[derive(Clone)]
enum SubmenuAction {
    SetDefault,
    Move,
}

struct Submenu {
    target: AudioObject,
    items: Vec<(&'static str, SubmenuAction)>,
    selected: usize,
}

struct MoveMode {
    stream: AudioObject,
    saved_tab: Tab,
    saved_focus_id: Option<String>,
    saved_focus_ch: usize,
}

struct Notice {
    text: String,
    is_error: bool,
    expires_at: Instant,
}

enum DisplayLine {
    Channel {
        object: Box<AudioObject>,
        ch_idx: usize,
        channels: usize,
        tree: &'static str,
        is_move_current: bool,
    },
    Spacer,
}

struct TuiApp {
    mode: BackendMode,
    backend: Option<Backend>,
    snapshot: Snapshot,
    offline: bool,
    theme: Theme,
    tab: Tab,
    focus_id: Option<String>,
    focus_ch: usize,
    locked: BTreeMap<String, bool>,
    top_line: usize,
    submenu: Option<Submenu>,
    move_mode: Option<MoveMode>,
    help: bool,
    search_active: bool,
    search_query: String,
    notice: Option<Notice>,
    last_refresh: Instant,
    last_reconnect: Instant,
    should_quit: bool,
}

impl TuiApp {
    fn new(mode: BackendMode, backend: Backend, snapshot: Snapshot) -> Self {
        let now = Instant::now();
        Self {
            mode,
            backend: Some(backend),
            snapshot,
            offline: false,
            theme: Theme::load(),
            tab: Tab::Outputs,
            focus_id: None,
            focus_ch: 0,
            locked: BTreeMap::new(),
            top_line: 0,
            submenu: None,
            move_mode: None,
            help: false,
            search_active: false,
            search_query: String::new(),
            notice: None,
            last_refresh: now,
            last_reconnect: now,
            should_quit: false,
        }
    }

    fn is_locked(&self, id: &str) -> bool {
        self.locked.get(id).copied().unwrap_or(true)
    }

    fn set_notice(&mut self, text: impl Into<String>, is_error: bool) {
        self.notice = Some(Notice {
            text: text.into(),
            is_error,
            expires_at: Instant::now() + NOTICE_TTL,
        });
    }

    fn expire_notice(&mut self) {
        if self
            .notice
            .as_ref()
            .is_some_and(|n| Instant::now() >= n.expires_at)
        {
            self.notice = None;
        }
    }

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        if let Some(backend) = self.backend.as_mut() {
            match backend.snapshot() {
                Ok(snapshot) => {
                    self.snapshot = snapshot;
                    self.offline = false;
                }
                Err(err) => {
                    self.offline = true;
                    self.backend = None;
                    self.set_notice(format!("Backend disconnected: {err:#}"), true);
                }
            }
        } else if self.last_reconnect.elapsed() >= Duration::from_secs(2) {
            self.last_reconnect = Instant::now();
            if let Ok(mut backend) = Backend::connect(self.mode)
                && let Ok(snapshot) = backend.snapshot()
            {
                self.backend = Some(backend);
                self.snapshot = snapshot;
                self.offline = false;
                self.set_notice("Reconnected", false);
            }
        }
    }

    fn build_lines(&self) -> Vec<DisplayLine> {
        let mut lines = Vec::new();

        if let Some(mv) = self.move_mode.as_ref() {
            let target_kind = stream_target_kind(&mv.stream.media_class);
            let mut devices: Vec<&AudioObject> = self
                .snapshot
                .objects
                .iter()
                .filter(|o| o.kind == target_kind && o.is_policy_device())
                .collect();
            devices.sort_by(|a, b| {
                b.is_default
                    .cmp(&a.is_default)
                    .then_with(|| a.display_label().cmp(&b.display_label()))
                    .then_with(|| a.id.cmp(&b.id))
            });
            for (dev_idx, device) in devices.iter().enumerate() {
                let channels = device
                    .volume
                    .as_ref()
                    .map(|v| v.channels.len().max(1))
                    .unwrap_or(1);
                let is_current = mv.stream.targets.contains(&device.id);
                for ch_idx in 0..channels {
                    let tree = if ch_idx == 0 && device.is_default {
                        "*"
                    } else {
                        " "
                    };
                    lines.push(DisplayLine::Channel {
                        object: Box::new((*device).clone()),
                        ch_idx,
                        channels,
                        tree,
                        is_move_current: is_current,
                    });
                }
                if dev_idx + 1 < devices.len() {
                    lines.push(DisplayLine::Spacer);
                }
            }
            return lines;
        }

        let device_kind = match self.tab {
            Tab::Outputs => Kind::Sink,
            Tab::Inputs => Kind::Source,
        };
        let mut devices: Vec<&AudioObject> = self
            .snapshot
            .objects
            .iter()
            .filter(|o| o.kind == device_kind)
            .collect();
        devices.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.display_label().cmp(&b.display_label()))
                .then_with(|| a.id.cmp(&b.id))
        });

        let device_ids: BTreeSet<&str> = devices.iter().map(|d| d.id.as_str()).collect();
        let all_sink_ids: BTreeSet<&str> = self
            .snapshot
            .objects
            .iter()
            .filter(|o| o.kind == Kind::Sink)
            .map(|o| o.id.as_str())
            .collect();

        let mut streams_by_device: BTreeMap<&str, Vec<&AudioObject>> = BTreeMap::new();
        let mut unassigned: Vec<&AudioObject> = Vec::new();

        for obj in self
            .snapshot
            .objects
            .iter()
            .filter(|o| o.kind == Kind::Stream)
        {
            let capture = is_capture_stream(&obj.media_class);
            let matched_here: Vec<&str> = obj
                .targets
                .iter()
                .map(String::as_str)
                .filter(|t| device_ids.contains(t))
                .collect();

            if !matched_here.is_empty() {
                for target_id in matched_here {
                    streams_by_device.entry(target_id).or_default().push(obj);
                }
            } else {
                let is_monitor_capture = capture
                    && obj
                        .targets
                        .iter()
                        .any(|t| all_sink_ids.contains(t.as_str()));
                let belongs_here = match self.tab {
                    Tab::Outputs => !capture,
                    Tab::Inputs => capture && !is_monitor_capture,
                };
                if belongs_here {
                    unassigned.push(obj);
                }
            }
        }

        let query = self.search_query.trim();
        let mut groups: Vec<(&AudioObject, Vec<&AudioObject>)> = Vec::new();

        for device in devices {
            let mut children = streams_by_device
                .remove(device.id.as_str())
                .unwrap_or_default();
            children.sort_by(|a, b| {
                a.display_label()
                    .cmp(&b.display_label())
                    .then_with(|| a.id.cmp(&b.id))
            });
            if query.is_empty() {
                groups.push((device, children));
            } else {
                let dev_hit = fuzzy_matches_object(query, device);
                let matching_children: Vec<&AudioObject> = children
                    .into_iter()
                    .filter(|c| fuzzy_matches_object(query, c))
                    .collect();
                if dev_hit || !matching_children.is_empty() {
                    groups.push((device, matching_children));
                }
            }
        }

        unassigned.sort_by(|a, b| {
            a.display_label()
                .cmp(&b.display_label())
                .then_with(|| a.id.cmp(&b.id))
        });
        let filtered_unassigned: Vec<&AudioObject> = unassigned
            .into_iter()
            .filter(|s| query.is_empty() || fuzzy_matches_object(query, s))
            .collect();

        let total_groups = groups.len() + usize::from(!filtered_unassigned.is_empty());

        for (group_idx, (device, children)) in groups.into_iter().enumerate() {
            let has_children = !children.is_empty();
            let dev_channels = device
                .volume
                .as_ref()
                .map(|v| v.channels.len().max(1))
                .unwrap_or(1);
            for ch_idx in 0..dev_channels {
                let tree = if ch_idx == 0 {
                    if device.is_default { "*" } else { " " }
                } else if has_children {
                    " │"
                } else {
                    " "
                };
                lines.push(DisplayLine::Channel {
                    object: Box::new(device.clone()),
                    ch_idx,
                    channels: dev_channels,
                    tree,
                    is_move_current: false,
                });
            }

            let child_count = children.len();
            for (child_idx, child) in children.into_iter().enumerate() {
                let is_last_child = child_idx + 1 == child_count;
                let ch_count = child
                    .volume
                    .as_ref()
                    .map(|v| v.channels.len().max(1))
                    .unwrap_or(1);
                for ch_idx in 0..ch_count {
                    let tree = if ch_idx == 0 {
                        if is_last_child { " └─" } else { " ├─" }
                    } else if is_last_child {
                        " "
                    } else {
                        " │"
                    };
                    lines.push(DisplayLine::Channel {
                        object: Box::new(child.clone()),
                        ch_idx,
                        channels: ch_count,
                        tree,
                        is_move_current: false,
                    });
                }
            }

            if group_idx + 1 < total_groups {
                lines.push(DisplayLine::Spacer);
            }
        }

        for (u_idx, stream) in filtered_unassigned.iter().enumerate() {
            let ch_count = stream
                .volume
                .as_ref()
                .map(|v| v.channels.len().max(1))
                .unwrap_or(1);
            for ch_idx in 0..ch_count {
                lines.push(DisplayLine::Channel {
                    object: Box::new((*stream).clone()),
                    ch_idx,
                    channels: ch_count,
                    tree: " ",
                    is_move_current: false,
                });
            }
            if u_idx + 1 < filtered_unassigned.len() {
                lines.push(DisplayLine::Spacer);
            }
        }

        lines
    }

    fn resolve_focus(&mut self, lines: &[DisplayLine]) -> Option<usize> {
        if let Some(id) = self.focus_id.as_deref() {
            if let Some(idx) = lines.iter().position(|line| {
                matches!(
                    line,
                    DisplayLine::Channel { object, ch_idx, .. }
                        if object.id == id && *ch_idx == self.focus_ch
                )
            }) {
                return Some(idx);
            }
            if let Some(idx) = lines.iter().position(
                |line| matches!(line, DisplayLine::Channel { object, .. } if object.id == id),
            ) {
                if let Some(DisplayLine::Channel { ch_idx, .. }) = lines.get(idx) {
                    self.focus_ch = *ch_idx;
                }
                return Some(idx);
            }
        }
        for (idx, line) in lines.iter().enumerate() {
            if let DisplayLine::Channel { object, ch_idx, .. } = line {
                self.focus_id = Some(object.id.clone());
                self.focus_ch = *ch_idx;
                return Some(idx);
            }
        }
        self.focus_id = None;
        self.focus_ch = 0;
        None
    }

    fn move_focus(&mut self, down: bool) {
        let lines = self.build_lines();
        let Some(current) = self.resolve_focus(&lines) else {
            return;
        };
        let (cur_id, locked) = match lines.get(current) {
            Some(DisplayLine::Channel { object, .. }) => {
                (object.id.as_str(), self.is_locked(&object.id))
            }
            _ => return,
        };

        let target_idx = if down {
            let mut idx = current + 1;
            while idx < lines.len() {
                if let Some(DisplayLine::Channel { object, .. }) = lines.get(idx)
                    && (!locked || object.id != cur_id)
                {
                    break;
                }
                idx += 1;
            }
            (idx < lines.len()).then_some(idx)
        } else {
            let mut idx = current;
            let mut found = None;
            while idx > 0 {
                idx -= 1;
                if let Some(DisplayLine::Channel { object, ch_idx, .. }) = lines.get(idx)
                    && (!locked || object.id != cur_id)
                {
                    if locked && *ch_idx > 0 {
                        // Land on channel 0 of the previous object when locked.
                        let target_id = object.id.as_str();
                        let first_ch = lines
                            .iter()
                            .position(|l| {
                                matches!(l, DisplayLine::Channel { object: o, .. } if o.id == target_id)
                            })
                            .unwrap_or(idx);
                        found = Some(first_ch);
                    } else {
                        found = Some(idx);
                    }
                    break;
                }
            }
            found
        };

        if let Some(next) = target_idx
            && let Some(DisplayLine::Channel { object, ch_idx, .. }) = lines.get(next)
        {
            self.focus_id = Some(object.id.clone());
            self.focus_ch = *ch_idx;
        }
    }

    fn jump_edge(&mut self, to_end: bool) {
        let lines = self.build_lines();
        let target = if to_end {
            lines
                .iter()
                .rposition(|l| matches!(l, DisplayLine::Channel { .. }))
        } else {
            lines
                .iter()
                .position(|l| matches!(l, DisplayLine::Channel { .. }))
        };
        if let Some(idx) = target
            && let Some(DisplayLine::Channel { object, ch_idx, .. }) = lines.get(idx)
        {
            self.focus_id = Some(object.id.clone());
            self.focus_ch = *ch_idx;
        }
    }

    fn execute_action(&mut self, action: Action, ok_notice: Option<String>) {
        if self.offline {
            self.set_notice("Offline — read-only", true);
            return;
        }
        let Some(backend) = self.backend.as_mut() else {
            self.offline = true;
            self.set_notice("Offline — read-only", true);
            return;
        };
        match backend.execute(&action) {
            Ok(()) => {
                if let Some(msg) = ok_notice {
                    self.set_notice(msg, false);
                }
                self.refresh();
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if msg.contains("backend_unavailable") {
                    self.offline = true;
                    self.backend = None;
                }
                self.set_notice(msg, true);
            }
        }
    }

    fn adjust_volume(&mut self, delta_pct: f64) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        let Some(DisplayLine::Channel { object, ch_idx, .. }) = lines.get(idx) else {
            return;
        };
        let Some(vol) = object.volume.as_ref() else {
            return;
        };
        let locked = self.is_locked(&object.id);
        let mut gains = vol.channel_gains();
        if locked {
            for slot in &mut gains {
                *slot = apply_step_channel(*slot, VolumeStep::Percent(delta_pct), StepDir::Inc);
            }
        } else if let Some(slot) = gains.get_mut(*ch_idx) {
            *slot = apply_step_channel(*slot, VolumeStep::Percent(delta_pct), StepDir::Inc);
        }
        self.execute_action(
            Action::Volume {
                object: object.as_ref().clone(),
                linear: gains,
            },
            None,
        );
    }

    fn set_volume_percent(&mut self, pct: f64) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        let Some(DisplayLine::Channel { object, ch_idx, .. }) = lines.get(idx) else {
            return;
        };
        let Some(vol) = object.volume.as_ref() else {
            return;
        };
        let target = percent_to_linear(pct.clamp(0.0, MAX_VOLUME_PERCENT));
        let locked = self.is_locked(&object.id);
        let mut gains = vol.channel_gains();
        if locked {
            gains.fill(target);
        } else if let Some(slot) = gains.get_mut(*ch_idx) {
            *slot = target;
        }
        self.execute_action(
            Action::Volume {
                object: object.as_ref().clone(),
                linear: gains,
            },
            None,
        );
    }

    fn toggle_mute(&mut self) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        let Some(DisplayLine::Channel { object, .. }) = lines.get(idx) else {
            return;
        };
        let next = !object.mute;
        self.execute_action(
            Action::Mute {
                object: object.as_ref().clone(),
                muted: next,
            },
            None,
        );
    }

    fn toggle_lock(&mut self) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        if let Some(DisplayLine::Channel { object, .. }) = lines.get(idx) {
            let next = !self.is_locked(&object.id);
            self.locked.insert(object.id.clone(), next);
        }
    }

    fn set_default_focused(&mut self) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        let Some(DisplayLine::Channel { object, .. }) = lines.get(idx) else {
            return;
        };
        if !object.is_policy_device() {
            return;
        }
        let label = object.display_label();
        self.execute_action(
            Action::Default {
                object: object.as_ref().clone(),
            },
            Some(format!("Default: {label}")),
        );
    }

    fn open_submenu(&mut self) {
        let lines = self.build_lines();
        let Some(idx) = self.resolve_focus(&lines) else {
            return;
        };
        let Some(DisplayLine::Channel { object, .. }) = lines.get(idx) else {
            return;
        };
        let items = if object.is_policy_device() {
            vec![("Set as default", SubmenuAction::SetDefault)]
        } else {
            vec![("Move", SubmenuAction::Move)]
        };
        self.submenu = Some(Submenu {
            target: object.as_ref().clone(),
            items,
            selected: 0,
        });
    }

    fn enter_move_mode(&mut self, stream: AudioObject) {
        self.move_mode = Some(MoveMode {
            stream,
            saved_tab: self.tab,
            saved_focus_id: self.focus_id.clone(),
            saved_focus_ch: self.focus_ch,
        });
        self.focus_id = None;
        self.focus_ch = 0;
        self.top_line = 0;
    }

    fn exit_move_mode(&mut self) {
        if let Some(mv) = self.move_mode.take() {
            self.tab = mv.saved_tab;
            self.focus_id = mv.saved_focus_id;
            self.focus_ch = mv.saved_focus_ch;
            self.top_line = 0;
        }
    }

    fn handle_paste(&mut self, text: &str) {
        if !self.search_active {
            return;
        }
        let sanitized: String = text
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\t') && !c.is_control())
            .collect();
        if !sanitized.is_empty() {
            self.search_query.push_str(&sanitized);
            self.top_line = 0;
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        if self.help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?')
            ) {
                self.help = false;
            }
            return;
        }

        if let Some(sub) = self.submenu.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.submenu = None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if !sub.items.is_empty() {
                        sub.selected = (sub.selected + 1) % sub.items.len();
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if !sub.items.is_empty() {
                        sub.selected = (sub.selected + sub.items.len() - 1) % sub.items.len();
                    }
                }
                KeyCode::Enter => {
                    let chosen = sub.items.get(sub.selected).map(|(_, a)| a.clone());
                    let target = sub.target.clone();
                    self.submenu = None;
                    if let Some(action) = chosen {
                        match action {
                            SubmenuAction::SetDefault => {
                                let label = target.display_label();
                                self.execute_action(
                                    Action::Default { object: target },
                                    Some(format!("Default: {label}")),
                                );
                            }
                            SubmenuAction::Move => {
                                self.enter_move_mode(target);
                            }
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if self.search_active {
            match key.code {
                KeyCode::Enter => {
                    self.search_active = false;
                }
                KeyCode::Esc => {
                    self.search_active = false;
                    self.search_query.clear();
                    self.top_line = 0;
                }
                KeyCode::Backspace => {
                    if let Some((idx, _)) = self.search_query.grapheme_indices(true).next_back() {
                        self.search_query.truncate(idx);
                        self.top_line = 0;
                    }
                }
                KeyCode::Char(c) if !c.is_control() => {
                    self.search_query.push(c);
                    self.top_line = 0;
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if self.move_mode.is_some() {
                    self.exit_move_mode();
                } else if !self.search_query.is_empty() && key.code == KeyCode::Esc {
                    self.search_query.clear();
                    self.top_line = 0;
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Char('?') => self.help = true,
            KeyCode::F(1) if self.move_mode.is_none() => {
                self.tab = Tab::Outputs;
                self.top_line = 0;
            }
            KeyCode::F(2) if self.move_mode.is_none() => {
                self.tab = Tab::Inputs;
                self.top_line = 0;
            }
            KeyCode::Tab | KeyCode::BackTab if self.move_mode.is_none() => {
                self.tab = self.tab.toggle();
                self.top_line = 0;
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::PageDown => self.move_focus(true),
            KeyCode::Char('k') | KeyCode::Up | KeyCode::PageUp => self.move_focus(false),
            KeyCode::Char('g') | KeyCode::Home => self.jump_edge(false),
            KeyCode::Char('G') | KeyCode::End => self.jump_edge(true),
            KeyCode::Char('h') => self.adjust_volume(-1.0),
            KeyCode::Char('l') => self.adjust_volume(1.0),
            KeyCode::Char('H') => self.adjust_volume(-10.0),
            KeyCode::Char('L') => self.adjust_volume(10.0),
            KeyCode::Left => {
                let step = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    -10.0
                } else {
                    -1.0
                };
                self.adjust_volume(step);
            }
            KeyCode::Right => {
                let step = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    10.0
                } else {
                    1.0
                };
                self.adjust_volume(step);
            }
            KeyCode::Char(d @ '0'..='9') => {
                let n = u32::from(d as u8 - b'0');
                let pct = if n == 0 { 100.0 } else { f64::from(n * 10) };
                self.set_volume_percent(pct);
            }
            KeyCode::Char('m') => self.toggle_mute(),
            KeyCode::Char(' ') => self.toggle_lock(),
            KeyCode::Char('d') if self.move_mode.is_none() => self.set_default_focused(),
            KeyCode::Char('r') if self.move_mode.is_none() => {
                let lines = self.build_lines();
                if let Some(idx) = self.resolve_focus(&lines)
                    && let Some(DisplayLine::Channel { object, .. }) = lines.get(idx)
                    && object.kind == Kind::Stream
                {
                    self.enter_move_mode(object.as_ref().clone());
                }
            }
            KeyCode::Char('/') if self.move_mode.is_none() => {
                self.search_active = true;
            }
            KeyCode::Enter => {
                if self.move_mode.is_some() {
                    let lines = self.build_lines();
                    let chosen = self
                        .resolve_focus(&lines)
                        .and_then(|idx| match lines.get(idx) {
                            Some(DisplayLine::Channel { object, .. }) => Some(object.clone()),
                            _ => None,
                        });
                    if let Some(target) = chosen
                        && let Some(mv) = self.move_mode.take()
                    {
                        self.tab = mv.saved_tab;
                        self.focus_id = Some(mv.stream.id.clone());
                        self.focus_ch = 0;
                        self.top_line = 0;
                        let label = target.display_label();
                        self.execute_action(
                            Action::Move {
                                object: mv.stream,
                                target,
                            },
                            Some(format!("Moved -> {label}")),
                        );
                    }
                } else {
                    self.open_submenu();
                }
            }
            _ => {}
        }
    }

    fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let base_style = Style::default().bg(self.theme.bg).fg(self.theme.fg);
        frame.render_widget(Block::default().style(base_style), area);

        let show_spacers = area.height >= 8;
        let show_menu = area.height >= 2;
        let show_info = area.height >= 4;

        let mut lines = self.build_lines();
        if !show_spacers {
            lines.retain(|l| !matches!(l, DisplayLine::Spacer));
        }
        let focused_idx = self.resolve_focus(&lines);

        let list_top_y = area.y + u16::from(show_menu);
        let chrome_rows = u16::from(show_menu) + u16::from(show_info);
        let visible_rows = usize::from(area.height.saturating_sub(chrome_rows));

        if let Some(f_idx) = focused_idx {
            if f_idx < self.top_line {
                self.top_line = f_idx;
            } else if visible_rows > 0 && f_idx >= self.top_line + visible_rows {
                self.top_line = f_idx + 1 - visible_rows;
            }
        } else {
            self.top_line = 0;
        }

        if show_menu {
            self.render_menu(frame, area, !show_info);
        }
        self.render_bars(
            frame,
            Rect {
                x: area.x,
                y: list_top_y,
                width: area.width,
                height: visible_rows as u16,
            },
            &lines,
            focused_idx,
            visible_rows,
        );
        if show_info {
            self.render_info(frame, area, &lines, focused_idx, visible_rows);
        } else if area.height == 1 && self.search_active {
            self.render_search_line(frame, area);
        }

        if self.submenu.is_some() {
            self.render_submenu(frame, area);
        }
        if self.help {
            self.render_help(frame, area);
        }
    }

    fn render_search_line(&self, frame: &mut Frame, rect: Rect) {
        let prompt = Line::from(vec![
            Span::styled(
                format!("/{}", self.search_query),
                Style::default().fg(self.theme.accent).bg(self.theme.bg),
            ),
            Span::styled(
                "_",
                Style::default()
                    .fg(self.theme.accent)
                    .bg(self.theme.bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(prompt).style(Style::default().bg(self.theme.bg)),
            rect,
        );
    }

    fn render_menu(&self, frame: &mut Frame, area: Rect, inline_status: bool) {
        let rect = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        if inline_status && self.search_active {
            self.render_search_line(frame, rect);
            return;
        }
        if inline_status && let Some(notice) = self.notice.as_ref() {
            let color = if notice.is_error {
                self.theme.error
            } else {
                self.theme.hint
            };
            frame.render_widget(
                Paragraph::new(notice.text.as_str())
                    .style(Style::default().fg(color).bg(self.theme.bg)),
                rect,
            );
            return;
        }

        let cols = usize::from(area.width.saturating_sub(1));

        let line = if let Some(mv) = self.move_mode.as_ref() {
            let kind_str = if is_capture_stream(&mv.stream.media_class) {
                "input"
            } else {
                "output"
            };
            let text = if area.width >= 26 {
                format!("Select new {kind_str} device:")
            } else {
                format!("Move -> {kind_str}:")
            };
            Line::from(Span::styled(text, Style::default().fg(self.theme.fg)))
        } else {
            let active = Style::default()
                .fg(self.theme.fg)
                .add_modifier(Modifier::BOLD);
            let inactive = Style::default()
                .fg(self.theme.muted)
                .add_modifier(Modifier::DIM);
            let (out_title, in_title, sep, help_hint) = if area.width >= 44 {
                ("F1 Output", "F2 Input", "  ", "? - help")
            } else if area.width >= 24 {
                ("F1 Out", "F2 In", "  ", "?")
            } else if area.width >= 12 {
                ("Out", "In", " ", "?")
            } else {
                ("O", "I", " ", "")
            };
            let offline_tag = if self.offline {
                if area.width >= 30 { "  Offline" } else { " !" }
            } else {
                ""
            };
            let left_len = out_title.len() + sep.len() + in_title.len() + offline_tag.len();

            let mut spans = vec![
                Span::styled(
                    out_title,
                    if self.tab == Tab::Outputs {
                        active
                    } else {
                        inactive
                    },
                ),
                Span::raw(sep),
                Span::styled(
                    in_title,
                    if self.tab == Tab::Inputs {
                        active
                    } else {
                        inactive
                    },
                ),
            ];
            if self.offline {
                spans.push(Span::styled(
                    offline_tag,
                    Style::default()
                        .fg(self.theme.error)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if !help_hint.is_empty() && cols > left_len + help_hint.len() {
                let pad = cols.saturating_sub(left_len + help_hint.len());
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(help_hint, inactive));
            }
            Line::from(spans)
        };

        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(self.theme.bg)),
            rect,
        );
    }

    fn render_bars(
        &self,
        frame: &mut Frame,
        area: Rect,
        lines: &[DisplayLine],
        focused_idx: Option<usize>,
        visible_rows: usize,
    ) {
        if area.height == 0 || area.width == 0 || visible_rows == 0 {
            return;
        }
        if lines.is_empty() {
            let msg = if self.search_query.is_empty() {
                "no data"
            } else {
                "no matches"
            };
            let y = area.y + (visible_rows / 2) as u16;
            let x = area.x + area.width.saturating_sub(msg.len() as u16) / 2;
            frame.render_widget(
                Paragraph::new(msg).style(
                    Style::default()
                        .fg(self.theme.muted)
                        .bg(self.theme.bg)
                        .add_modifier(Modifier::DIM),
                ),
                Rect {
                    x,
                    y,
                    width: (msg.len() as u16).min(area.width),
                    height: 1,
                },
            );
            return;
        }

        let focused_obj_id = focused_idx.and_then(|i| match lines.get(i) {
            Some(DisplayLine::Channel { object, .. }) => Some(object.id.as_str()),
            _ => None,
        });

        let width = usize::from(area.width);
        let cols = width.saturating_sub(1);

        for (row_offset, line) in lines
            .iter()
            .skip(self.top_line)
            .take(visible_rows)
            .enumerate()
        {
            let abs_idx = self.top_line + row_offset;
            let row_rect = Rect {
                x: area.x,
                y: area.y + row_offset as u16,
                width: area.width,
                height: 1,
            };

            let DisplayLine::Channel {
                object,
                ch_idx,
                channels,
                tree,
                is_move_current,
            } = line
            else {
                continue;
            };

            let locked = self.is_locked(&object.id);
            let is_focused = focused_idx == Some(abs_idx);
            let is_same_obj = focused_obj_id == Some(object.id.as_str());

            let (focus_bold, bracket_bold, arrow) = if is_focused {
                (true, true, '─')
            } else if is_same_obj {
                if locked {
                    (true, true, '─')
                } else {
                    (true, false, ' ')
                }
            } else {
                (false, false, ' ')
            };

            let (left_br, right_br) = if *channels == 1 {
                ('╶', '╴')
            } else if *ch_idx == 0 {
                ('┌', '┐')
            } else if *ch_idx + 1 == *channels {
                ('└', '┘')
            } else {
                ('├', '┤')
            };

            let pct = object
                .volume
                .as_ref()
                .and_then(|v| v.channels.get(*ch_idx))
                .map(|c| c.percent)
                .unwrap_or(0.0);
            let pct_display = pct.round() as u32;

            let mut text_style = Style::default().bg(self.theme.bg).fg(if object.mute {
                self.theme.muted
            } else {
                self.theme.fg
            });
            if focus_bold {
                text_style = text_style.add_modifier(Modifier::BOLD);
            }

            let mut bracket_style = Style::default().bg(self.theme.bg).fg(if *is_move_current {
                self.theme.success
            } else if object.mute {
                self.theme.error
            } else {
                self.theme.fg
            });
            if bracket_bold {
                bracket_style = bracket_style.add_modifier(Modifier::BOLD);
            }

            let arrow_style = Style::default()
                .bg(self.theme.bg)
                .fg(self.theme.fg)
                .add_modifier(Modifier::BOLD);

            // Ultra-narrow sliver (< 20 cols): show focus marker + truncated label + volume.
            if width < 20 {
                let marker = if is_focused || (is_same_obj && locked) {
                    "▸"
                } else if object.is_default && *ch_idx == 0 {
                    "*"
                } else {
                    " "
                };
                let marker_style = if is_focused || (is_same_obj && locked) {
                    Style::default()
                        .bg(self.theme.bg)
                        .fg(self.theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().bg(self.theme.bg).fg(self.theme.fg)
                };
                let mut spans = Vec::with_capacity(3);
                if width >= 8 {
                    let label_w = width.saturating_sub(5);
                    let label = if *ch_idx == 0 {
                        pulsemixer_truncate(
                            &object.display_label(),
                            label_w.saturating_sub(1),
                            label_w,
                        )
                    } else {
                        " ".repeat(label_w)
                    };
                    spans.push(Span::styled(marker, marker_style));
                    spans.push(Span::styled(label, text_style));
                    spans.push(Span::styled(
                        format!("{pct_display:>3}"),
                        if object.mute {
                            Style::default().bg(self.theme.bg).fg(self.theme.error)
                        } else {
                            text_style
                        },
                    ));
                } else {
                    spans.push(Span::styled(marker, marker_style));
                    spans.push(Span::styled(format!("{pct_display:>3}"), text_style));
                }
                frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
                continue;
            }

            // Responsive geometry across Full (>= 60), Compact (34..60), and Squished (20..34).
            let compact_tree: &str = if width < 34 {
                match *tree {
                    " ├─" => "├",
                    " └─" => "└",
                    " │" => "│",
                    other => other,
                }
            } else {
                tree
            };
            let tree_len = compact_tree.chars().count();
            let show_arrows = width >= 34;

            let (label_width, max_before_tilde, seg) = if width >= 60 {
                // Full authentic pulsemixer geometry.
                let off = (6 * (cols / if cols <= 60 { 43 } else { 25 })).saturating_sub(tree_len);
                let raw_bar = cols.saturating_sub(31 + off + tree_len);
                let seg = (raw_bar / 3).max(1);
                (22 + off, 20 + off, seg)
            } else if width >= 34 {
                // Compact pulsemixer: keep arrows, brackets, and 3-color bar scaled to width.
                let overhead = tree_len + 9; // " 100 " (5) + arrow (1) + [ (1) + ] (1) + arrow (1)
                let avail = cols.saturating_sub(overhead);
                let target_label = (avail * 42 / 100).clamp(7, 20);
                let seg = (avail.saturating_sub(target_label) / 3).max(1);
                let bar_len = seg * 3;
                let label_w = avail.saturating_sub(bar_len).max(4);
                (label_w, label_w.saturating_sub(2).max(3), seg)
            } else {
                // Squished (20..34 cols): drop outer arrows, keep compact label + vol + 3-color bar.
                let overhead = tree_len + 6; // " 100" (4) + [ (1) + ] (1)
                let avail = width.saturating_sub(overhead);
                let target_label = (avail * 45 / 100).clamp(5, 12);
                let seg = (avail.saturating_sub(target_label) / 3).max(1);
                let bar_len = seg * 3;
                let label_w = avail.saturating_sub(bar_len).max(4);
                (label_w, label_w.saturating_sub(1).max(3), seg)
            };

            let bar_len = seg * 3;
            let label = if *ch_idx == 0 {
                pulsemixer_truncate(&object.display_label(), max_before_tilde, label_width)
            } else {
                " ".repeat(label_width)
            };

            let filled = ((bar_len as f64) * pct.clamp(0.0, MAX_VOLUME_PERCENT)
                / MAX_VOLUME_PERCENT) as usize;
            let filled = filled.min(bar_len);
            let on_ch = if object.mute { '▯' } else { '▮' };

            let mut spans = Vec::with_capacity(10);
            spans.push(Span::styled(
                compact_tree,
                Style::default().bg(self.theme.bg).fg(self.theme.fg),
            ));
            spans.push(Span::styled(label, text_style));
            if show_arrows {
                spans.push(Span::styled(format!(" {pct_display:<3} "), text_style));
                spans.push(Span::styled(arrow.to_string(), arrow_style));
            } else {
                let squished_vol_style = if is_focused || (is_same_obj && locked) {
                    Style::default()
                        .bg(self.theme.bg)
                        .fg(self.theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    text_style
                };
                spans.push(Span::styled(
                    format!(" {pct_display:<3}"),
                    squished_vol_style,
                ));
            }
            spans.push(Span::styled(left_br.to_string(), bracket_style));

            let seg_colors = [self.theme.success, self.theme.accent, self.theme.error];
            for (seg_idx, &color) in seg_colors.iter().enumerate() {
                let seg_start = seg_idx * seg;
                let seg_filled = filled.saturating_sub(seg_start).min(seg);
                let seg_empty = seg.saturating_sub(seg_filled);
                let mut seg_text = String::with_capacity(seg * 3);
                for _ in 0..seg_filled {
                    seg_text.push(on_ch);
                }
                for _ in 0..seg_empty {
                    seg_text.push('-');
                }
                let mut seg_style = Style::default().bg(self.theme.bg).fg(color);
                if focus_bold {
                    seg_style = seg_style.add_modifier(Modifier::BOLD);
                }
                spans.push(Span::styled(seg_text, seg_style));
            }

            spans.push(Span::styled(right_br.to_string(), bracket_style));
            if show_arrows {
                spans.push(Span::styled(arrow.to_string(), arrow_style));
            }

            frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
        }
    }

    fn render_info(
        &self,
        frame: &mut Frame,
        area: Rect,
        lines: &[DisplayLine],
        focused_idx: Option<usize>,
        visible_rows: usize,
    ) {
        let rect = Rect {
            x: area.x,
            y: area.y + area.height.saturating_sub(1),
            width: area.width,
            height: 1,
        };
        let cols = usize::from(area.width.saturating_sub(1));

        if self.search_active {
            self.render_search_line(frame, rect);
            return;
        }

        let Some(idx) = focused_idx else {
            if let Some(notice) = self.notice.as_ref() {
                let color = if notice.is_error {
                    self.theme.error
                } else {
                    self.theme.hint
                };
                frame.render_widget(
                    Paragraph::new(notice.text.as_str())
                        .style(Style::default().fg(color).bg(self.theme.bg)),
                    rect,
                );
            }
            return;
        };

        let Some(DisplayLine::Channel {
            object,
            ch_idx,
            channels,
            ..
        }) = lines.get(idx)
        else {
            return;
        };

        let locked = self.is_locked(&object.id);
        let side = if locked {
            "All".to_owned()
        } else if *channels == 1 {
            "Mono".to_owned()
        } else {
            object
                .volume
                .as_ref()
                .and_then(|v| v.channels.get(*ch_idx))
                .map(|c| pulsemixer_side_name(&c.name))
                .unwrap_or_else(|| format!("Ch {}", ch_idx + 1))
        };

        let bottom = self.top_line + visible_rows;
        let more = if bottom < lines.len() && self.top_line > 0 {
            '↕'
        } else if self.top_line > 0 {
            '↑'
        } else if bottom < lines.len() {
            '↓'
        } else {
            ' '
        };

        let lock_span = if locked {
            Span::styled("L", Style::default().fg(self.theme.error).bg(self.theme.bg))
        } else {
            Span::styled(
                "U",
                Style::default()
                    .fg(self.theme.muted)
                    .bg(self.theme.bg)
                    .add_modifier(Modifier::DIM),
            )
        };
        let mute_span = if object.mute {
            Span::styled("M", Style::default().fg(self.theme.error).bg(self.theme.bg))
        } else {
            Span::styled(
                "M",
                Style::default()
                    .fg(self.theme.muted)
                    .bg(self.theme.bg)
                    .add_modifier(Modifier::DIM),
            )
        };

        // On narrow terminals prioritize active notice or compact status cleanly.
        if area.width < 22 {
            let mut spans = vec![lock_span, Span::raw(" "), mute_span];
            let rem = usize::from(area.width).saturating_sub(5);
            if rem > 0 {
                let text = if let Some(notice) = self.notice.as_ref() {
                    notice.text.graphemes(true).take(rem).collect::<String>()
                } else {
                    side.graphemes(true).take(rem).collect::<String>()
                };
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    text,
                    Style::default().fg(self.theme.fg).bg(self.theme.bg),
                ));
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)).style(Style::default().bg(self.theme.bg)),
                rect,
            );
            return;
        }

        let sep = if area.width >= 36 { "  " } else { " " };
        let prefix_len = 3 + sep.len();

        let mut extra = String::new();
        if !self.search_query.is_empty() {
            extra.push_str(&format!(" /{}", self.search_query));
        }
        let notice_str = self
            .notice
            .as_ref()
            .map(|n| format!("  {}", n.text))
            .unwrap_or_default();

        let reserved =
            prefix_len + extra.graphemes(true).count() + notice_str.graphemes(true).count() + 2;
        let max_name = cols.saturating_sub(reserved);
        let full_name = format!("{}: {side}", object.display_label());
        let name = if full_name.graphemes(true).count() > max_name {
            if max_name > side.len() + 3 {
                let keep = max_name.saturating_sub(side.len() + 2);
                let trimmed: String = object.display_label().graphemes(true).take(keep).collect();
                format!("{}: {side}", trimmed.trim_end())
            } else {
                full_name.graphemes(true).take(max_name).collect()
            }
        } else {
            full_name
        };

        let used = prefix_len
            + name.graphemes(true).count()
            + extra.graphemes(true).count()
            + notice_str.graphemes(true).count();
        let pad = cols.saturating_sub(used + 1);

        let mut spans = vec![
            lock_span,
            Span::raw(" "),
            mute_span,
            Span::raw(sep),
            Span::styled(name, Style::default().fg(self.theme.fg).bg(self.theme.bg)),
        ];
        if !extra.is_empty() {
            spans.push(Span::styled(
                extra,
                Style::default().fg(self.theme.accent).bg(self.theme.bg),
            ));
        }
        if let Some(notice) = self.notice.as_ref() {
            let color = if notice.is_error {
                self.theme.error
            } else {
                self.theme.hint
            };
            spans.push(Span::styled(
                notice_str,
                Style::default().fg(color).bg(self.theme.bg),
            ));
        }
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(
            more.to_string(),
            Style::default().fg(self.theme.fg).bg(self.theme.bg),
        ));

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(self.theme.bg)),
            rect,
        );
    }

    fn render_submenu(&self, frame: &mut Frame, area: Rect) {
        let Some(sub) = self.submenu.as_ref() else {
            return;
        };
        let width = 30u16.min(area.width);
        let rect = Rect {
            x: area.x,
            y: area.y,
            width,
            height: area.height,
        };
        frame.render_widget(Clear, rect);
        let borders = if width >= 8 {
            Borders::RIGHT
        } else {
            Borders::NONE
        };
        let block = Block::default()
            .borders(borders)
            .border_style(Style::default().fg(self.theme.border))
            .style(Style::default().bg(self.theme.bg).fg(self.theme.fg));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let lines: Vec<Line> = sub
            .items
            .iter()
            .enumerate()
            .map(|(idx, (label, _))| {
                if idx == sub.selected {
                    Line::from(vec![
                        Span::styled(
                            " ─ ",
                            Style::default()
                                .fg(self.theme.fg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            *label,
                            Style::default()
                                .fg(self.theme.fg)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ])
                } else {
                    Line::from(Span::styled(
                        format!("   {label}"),
                        Style::default().fg(self.theme.fg),
                    ))
                }
            })
            .collect();

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_help(&self, frame: &mut Frame, area: Rect) {
        let w = 50u16.min(area.width);
        let h = 14u16.min(area.height);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: w,
            height: h,
        };
        frame.render_widget(Clear, rect);
        let borders = if w >= 14 && h >= 4 {
            Borders::ALL
        } else {
            Borders::NONE
        };
        let block = Block::default()
            .borders(borders)
            .border_style(Style::default().fg(self.theme.border))
            .style(Style::default().bg(self.theme.bg).fg(self.theme.fg));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let doc = [
            ("j k   ↑ ↓", "Navigation"),
            ("h l   ← →", "Change volume"),
            ("H L   Shift←  Shift→", "Change volume by 10"),
            ("1 2 3 .. 8 9 0", "Set volume to 10%-100%"),
            ("m", "Mute/Unmute"),
            ("Space", "Lock/Unlock channels"),
            ("Enter", "Context menu"),
            ("F1 F2", "Change modes"),
            ("Tab   Shift Tab", "Next/Previous mode"),
            ("/", "Fuzzy search"),
            ("Esc q", "Quit"),
        ];
        let compact_doc = [
            ("j/k", "Nav"),
            ("h/l H/L", "Vol ±1/10"),
            ("1-9,0", "10%-100%"),
            ("m / Spc", "Mute/Lock"),
            ("Enter", "Menu"),
            ("F1/F2", "Tabs"),
            ("/ ?", "Find/Help"),
            ("q/Esc", "Quit"),
        ];

        let lines: Vec<Line> = if inner.width >= 44 {
            let win_width = usize::from(inner.width.saturating_sub(2));
            let desc_maxlen = doc.iter().map(|(_, d)| d.len()).max().unwrap_or(0);
            doc.iter()
                .map(|(keys, desc)| {
                    let key_len = keys.graphemes(true).count();
                    let gap = win_width.saturating_sub(desc_maxlen + key_len);
                    Line::from(format!(" {keys}{}{desc}", " ".repeat(gap)))
                })
                .collect()
        } else {
            let win_width = usize::from(inner.width);
            compact_doc
                .iter()
                .map(|(keys, desc)| {
                    let gap = win_width.saturating_sub(keys.len() + desc.len()).max(1);
                    Line::from(format!("{keys}{}{desc}", " ".repeat(gap)))
                })
                .collect()
        };
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn pulsemixer_side_name(ch: &str) -> String {
    match ch.to_ascii_uppercase().as_str() {
        "FL" | "FRONT-LEFT" => "Left".to_owned(),
        "FR" | "FRONT-RIGHT" => "Right".to_owned(),
        "RL" | "REAR-LEFT" => "Rear Left".to_owned(),
        "RR" | "REAR-RIGHT" => "Rear Right".to_owned(),
        "FC" | "FRONT-CENTER" => "Center".to_owned(),
        "LFE" => "Subwoofer".to_owned(),
        "SL" | "SIDE-LEFT" => "Side left".to_owned(),
        "SR" | "SIDE-RIGHT" => "Side right".to_owned(),
        "MONO" => "Mono".to_owned(),
        _ => ch.to_owned(),
    }
}

fn pulsemixer_truncate(text: &str, max_before_tilde: usize, pad_width: usize) -> String {
    let count = text.graphemes(true).count();
    let shown = if count > max_before_tilde {
        let cut: String = text.graphemes(true).take(max_before_tilde).collect();
        format!("{}~", cut.trim_end())
    } else {
        text.to_owned()
    };
    let shown_len = shown.graphemes(true).count();
    if shown_len < pad_width {
        format!("{shown}{}", " ".repeat(pad_width - shown_len))
    } else {
        shown.graphemes(true).take(pad_width).collect()
    }
}

fn fuzzy_matches_object(query: &str, obj: &AudioObject) -> bool {
    fuzzy_subsequence(query, &obj.display_label())
        || fuzzy_subsequence(query, &obj.name)
        || fuzzy_subsequence(query, &obj.id)
        || obj
            .app
            .as_deref()
            .is_some_and(|app| fuzzy_subsequence(query, app))
}

fn fuzzy_subsequence(query: &str, haystack: &str) -> bool {
    let needle: Vec<String> = query
        .graphemes(true)
        .filter(|g| !g.chars().all(char::is_whitespace))
        .map(str::to_lowercase)
        .collect();
    if needle.is_empty() {
        return true;
    }
    let mut pos = 0usize;
    for g in haystack.graphemes(true) {
        if let Some(wanted) = needle.get(pos)
            && g.to_lowercase() == *wanted
        {
            pos += 1;
            if pos == needle.len() {
                return true;
            }
        }
    }
    false
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableBracketedPaste, LeaveAlternateScreen);
    }
}

fn run_tui(mode: BackendMode) -> Result<(), AppError> {
    let mut backend = Backend::connect(mode).map_err(AppError::from_backend)?;
    let snapshot = backend.snapshot().map_err(AppError::from_backend)?;

    let _guard = TerminalGuard::enter()
        .map_err(|e| AppError::runtime("io_error", format!("initializing terminal: {e}")))?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
        .map_err(|e| AppError::runtime("io_error", format!("creating terminal: {e}")))?;

    let mut app = TuiApp::new(mode, backend, snapshot);

    while !app.should_quit {
        app.expire_notice();
        if app.last_refresh.elapsed() >= Duration::from_millis(500) {
            app.refresh();
        }

        terminal
            .draw(|frame| app.render(frame))
            .map_err(|e| AppError::runtime("io_error", format!("rendering frame: {e}")))?;

        if event::poll(Duration::from_millis(100))
            .map_err(|e| AppError::runtime("io_error", format!("polling events: {e}")))?
        {
            match event::read()
                .map_err(|e| AppError::runtime("io_error", format!("reading event: {e}")))?
            {
                Event::Key(key) => app.handle_key(key),
                Event::Paste(text) => app.handle_paste(&text),
                Event::Resize(_, _) | Event::FocusGained | Event::FocusLost | Event::Mouse(_) => {}
            }
        }
    }

    Ok(())
}

// ============================================================================
// Entrypoint
// ============================================================================

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut backend_name: Option<String> = None;

    let (opts, result) = match parse_cli(&args) {
        Ok((opts, command)) => {
            let res = run_cli_command(opts, command, &mut backend_name);
            (opts, res)
        }
        Err(err) => {
            let json = args
                .iter()
                .take_while(|a| a.as_str() != "--")
                .any(|a| a == "--json");
            (
                GlobalOpts {
                    json,
                    ..GlobalOpts::default()
                },
                Err(err),
            )
        }
    };

    match result {
        Ok(()) => ExitCode::from(EXIT_OK),
        Err(err) => {
            if opts.json {
                let envelope = ErrorEnvelope {
                    schema_version: SCHEMA_VERSION,
                    backend: backend_name,
                    error: ErrorBody {
                        code: err.code,
                        message: err.message,
                        exit_code: err.exit_code,
                        candidates: err.candidates,
                    },
                };
                if let Ok(serialized) = serde_json::to_string_pretty(&envelope) {
                    eprintln!("{serialized}");
                }
            } else {
                eprintln!("bpm: {}", err.message);
                if !err.candidates.is_empty() {
                    eprintln!("candidates: {}", err.candidates.join(", "));
                }
            }
            ExitCode::from(err.exit_code)
        }
    }
}
