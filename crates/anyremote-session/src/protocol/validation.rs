use super::{
    ActivationOutcome, AppInfo, CleanupResult, Command, ControlRequest, CursorShape, DisplayInfo,
    InputCommand, InputOutcome, InputRequest, InputSnapshot, KeyboardEvent, LauncherInfo,
    ServerEvent, TrayIconInfo, ViewInfo, ViewTarget, WindowInfo, WindowRole, WindowsSessionInfo,
    WindowsSessionState,
};

impl ViewTarget {
    pub fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            match self {
                Self::Window { app_id, window_id } => app_id != 0 && window_id != 0,
                Self::Desktop { display_id } => display_id != 0,
            },
            "view lifetime identities must be nonzero"
        );
        Ok(())
    }
}

impl DisplayInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.display_id != 0 && self.revision != 0 && self.dpi != 0,
            "invalid display identity or revision"
        );
        anyhow::ensure!(
            !self.name.is_empty() && self.name.len() <= 1024 && !self.name.contains('\0'),
            "invalid display name"
        );
        anyhow::ensure!(
            (0..2).all(|axis| self.bounds[axis + 2] > self.bounds[axis]),
            "invalid display bounds"
        );
        Ok(())
    }
}

impl ViewInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::Window(window) => window.validate(),
            Self::Desktop(display) => display.validate(),
        }
    }
}

fn launcher_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')),
        "invalid configured launcher identity"
    );
    Ok(())
}

fn tray_icon_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')),
        "invalid tray icon identity"
    );
    Ok(())
}

impl TrayIconInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        tray_icon_id(&self.icon_id)?;
        anyhow::ensure!(
            !self.title.is_empty() && self.title.len() <= 1024 && !self.title.contains('\0'),
            "invalid tray icon title"
        );
        if let Some(app) = &self.app_name {
            anyhow::ensure!(
                !app.is_empty() && app.len() <= 1024 && !app.contains('\0'),
                "invalid tray icon app name"
            );
        }
        if let Some(png) = &self.icon_png {
            anyhow::ensure!(
                png.len() <= 65_536 && png.starts_with(b"\x89PNG\r\n\x1a\n"),
                "invalid tray icon PNG payload"
            );
        }
        Ok(())
    }
}

impl LauncherInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        launcher_id(&self.id)?;
        anyhow::ensure!(
            !self.label.is_empty() && self.label.len() <= 1024 && !self.label.contains('\0'),
            "invalid launcher label"
        );
        Ok(())
    }
}

impl AppInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.app_id != 0 && self.process_id != Some(0),
            "invalid APP identity"
        );
        if let Some(id) = &self.launcher_id {
            launcher_id(id)?;
        }
        anyhow::ensure!(
            !self.label.is_empty() && self.label.len() <= 1024 && !self.label.contains('\0'),
            "invalid APP label"
        );
        Ok(())
    }
}

impl WindowsSessionInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.session_identity.len() == 64
                && self.session_identity.bytes().all(|c| c.is_ascii_hexdigit())
                && self.generation != 0
                && self.revision != 0,
            "invalid Windows session identity or authority revision"
        );
        anyhow::ensure!(
            self.state != WindowsSessionState::RemoteAllowed
                || matches!(self.cleanup, CleanupResult::Complete),
            "remote authority cannot resume with pending native cleanup"
        );
        if let CleanupResult::Pending { error } = &self.cleanup {
            anyhow::ensure!(
                error.message.len() <= 4096 && !error.message.contains('\0'),
                "invalid Windows session cleanup diagnostic"
            );
        }
        Ok(())
    }
}

impl ControlRequest {
    /// Validate scalar wire limits before issuing native operations.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self.command {
            Command::SearchApplications { ref query } => super::validate_application_query(query)?,
            Command::LaunchExecutable {
                ref path,
                ref workspace,
            } => {
                super::validate_executable_path(path)?;
                if let Some(w) = workspace {
                    w.validate()?;
                }
            }
            Command::LaunchApp {
                launcher_id: ref id,
                ref workspace,
            } => {
                launcher_id(id)?;
                if let Some(w) = workspace {
                    w.validate()?;
                }
            }
            Command::ReadLauncherIcon {
                launcher_id: ref id,
            } => launcher_id(id)?,
            Command::RequestWindowClose { attachment } => {
                anyhow::ensure!(attachment != 0, "missing close attachment")
            }
            Command::CloseWindow { window_id } => {
                anyhow::ensure!(window_id != 0, "window ID must be nonzero")
            }
            Command::CloseApp { app_id } => anyhow::ensure!(app_id != 0, "APP ID must be nonzero"),
            Command::ReturnLocal { expected_revision } => anyhow::ensure!(
                expected_revision != 0,
                "expected session revision must be nonzero"
            ),
            Command::Attach { window_id } | Command::ReadWindowAsset { window_id, .. } => {
                anyhow::ensure!(window_id != 0, "window ID must be nonzero")
            }
            Command::AttachDesktop { display_id } => {
                anyhow::ensure!(display_id != 0, "display ID must be nonzero")
            }
            Command::StopMicrophone {
                attachment,
                generation,
            }
            | Command::StopAppAudio {
                attachment,
                generation,
            } => {
                anyhow::ensure!(
                    attachment != 0 && generation != 0,
                    "invalid APP audio lifetime"
                );
            }
            Command::StartSessionMicrophone { .. } => {}
            Command::StopSessionMicrophone { generation } => {
                anyhow::ensure!(generation != 0, "invalid session microphone generation");
            }
            Command::Detach { attachment }
            | Command::StartAppAudio { attachment, .. }
            | Command::RequestMicrophone { attachment }
            | Command::SelectView { attachment }
            | Command::Activate { attachment }
            | Command::RequestKeyframe { attachment } => {
                anyhow::ensure!(attachment != 0, "attachment must be nonzero")
            }
            Command::StartTrayAudio { ref icon_id, .. } => tray_icon_id(icon_id)?,
            Command::Resize { attachment, size } => anyhow::ensure!(
                attachment != 0 && size.iter().all(|n| *n > 0 && *n <= 16384),
                "invalid resize extent or attachment"
            ),
            Command::SetWindowViewport {
                ref workspace,
                attachment,
                size,
                dpi,
            } => {
                if let Some(w) = workspace {
                    w.validate()?;
                }

                anyhow::ensure!(
                    attachment != 0 && size.iter().all(|n| (64..=8192).contains(n)),
                    "invalid viewport extent or attachment"
                );
                validate_viewport_dpi(dpi)?;
            }
            Command::SetMappedWindowLayout {
                ref workspace,
                generation,
                anchor,
                ref windows,
            } => {
                if let Some(w) = workspace {
                    w.validate()?;
                }

                validate_mapped_window_layout(generation, anchor, windows)?;
            }
            Command::SetWindowMode {
                attachment,
                generation,
                ..
            } => anyhow::ensure!(
                attachment != 0 && generation != 0,
                "invalid window mode attachment or generation"
            ),
            Command::WindowHitTest {
                detached_feedback: _,
                presented_landings: _,
                layout_generation,
                attachment,
                mapping_id,
                window_id,
                point,
            } => {
                anyhow::ensure!(
                    layout_generation != Some(0),
                    "invalid window layout generation"
                );
                validate_hit_test(attachment, mapping_id, window_id, point)?;
            }
            Command::SetTrayIconWatch { ref icon_ids } => {
                anyhow::ensure!(
                    icon_ids.len() <= 64,
                    "watched tray icon count exceeds limit"
                );
                for (index, id) in icon_ids.iter().enumerate() {
                    tray_icon_id(id)?;
                    anyhow::ensure!(
                        !icon_ids[..index].iter().any(|prior| prior == id),
                        "duplicate watched tray icon identity"
                    );
                }
            }
            Command::ActivateTrayIcon { ref icon_id, .. } => tray_icon_id(icon_id)?,
            Command::InvokeMediaControl { window_id, .. } => {
                anyhow::ensure!(window_id != 0, "media control window ID must be nonzero");
            }
            Command::SetWindowOcclusion { ref attachments } => {
                anyhow::ensure!(
                    attachments.len() <= super::MAX_MAPPED_WINDOWS,
                    "occluded attachment count exceeds limit"
                );
                for (index, &attachment) in attachments.iter().enumerate() {
                    anyhow::ensure!(
                        attachment != 0 && !attachments[..index].contains(&attachment),
                        "zero or duplicate occluded attachment identity"
                    );
                }
            }
            Command::ReportClientDiagnostics { ref lines } => {
                anyhow::ensure!(
                    !lines.is_empty() && lines.len() <= 32,
                    "client diagnostics batch must contain 1..=32 lines"
                );
                for line in lines {
                    anyhow::ensure!(
                        !line.is_empty()
                            && line.len() <= 1024
                            && !line.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)),
                        "invalid client diagnostic line"
                    );
                }
            }
            Command::IdentifyClient { ref name } => {
                anyhow::ensure!(
                    !name.trim().is_empty()
                        && name.len() <= 256
                        && name.chars().count() <= 64
                        && !name.chars().any(char::is_control),
                    "invalid client identity name"
                );
            }
            _ => (),
        }
        Ok(())
    }
}

// WM_DPICHANGED represents each axis in a nonzero WORD. A deployment can
// preserve its scale when the requested DPI lies outside its driver's range.
fn validate_viewport_dpi(dpi: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        dpi != 0 && u16::try_from(dpi).is_ok(),
        "invalid viewport DPI"
    );
    Ok(())
}

fn validate_mapped_window_layout(
    generation: u64,
    anchor: u64,
    windows: &[super::MappedWindowLayoutEntry],
) -> anyhow::Result<()> {
    anyhow::ensure!(
        generation != 0 && (1..=super::MAX_MAPPED_WINDOWS).contains(&windows.len()),
        "invalid mapped window layout"
    );
    anyhow::ensure!(
        windows
            .iter()
            .any(|w| w.attachment == anchor && w.origin == [0, 0]),
        "missing layout anchor"
    );
    for (i, window) in windows.iter().enumerate() {
        anyhow::ensure!(
            window.attachment != 0
                && window.mapping_id != 0
                && windows[..i]
                    .iter()
                    .all(|w| w.attachment != window.attachment)
                && (0..2).all(|axis| (1..=16384).contains(&window.size[axis])
                    && window.origin[axis]
                        .checked_add(window.size[axis] as i32)
                        .is_some()),
            "invalid mapped client rectangle or identity"
        );
    }
    Ok(())
}

fn validate_hit_test(
    attachment: u64,
    mapping_id: u64,
    window_id: u64,
    point: [i32; 2],
) -> anyhow::Result<()> {
    anyhow::ensure!(
        attachment != 0 && mapping_id != 0 && window_id != 0,
        "invalid hit-test target"
    );
    validate_image_point(point)
}

fn validate_image_point(point: [i32; 2]) -> anyhow::Result<()> {
    anyhow::ensure!(
        point.into_iter().all(|v| (0..16384).contains(&v)),
        "hit outside maximum image extent"
    );
    Ok(())
}

impl WindowInfo {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.dpi != 0 && self.monitor_dpi != 0, "missing source DPI");
        anyhow::ensure!(
            self.app_name
                .as_ref()
                .is_none_or(|name| !name.is_empty() && name.len() <= 256 && !name.contains('\0')),
            "invalid source application name"
        );
        anyhow::ensure!(
            self.app_group_id.as_ref().is_none_or(|group| {
                !group.is_empty()
                    && group.len() <= 128
                    && group
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
            }),
            "invalid source application group identity"
        );
        anyhow::ensure!(
            self.process_start_time
                .is_none_or(|time| time != 0 && self.process_id != 0),
            "invalid source process identity"
        );
        anyhow::ensure!(
            self.window_id != 0 && self.app_id != 0,
            "window and APP identities must be nonzero"
        );
        anyhow::ensure!(
            self.parent_window_id
                .is_none_or(|parent| parent != 0 && parent != self.window_id),
            "invalid parent window identity"
        );
        anyhow::ensure!(
            self.role != WindowRole::Independent || self.parent_window_id.is_none(),
            "independent window cannot have an owner"
        );
        anyhow::ensure!(
            self.mode
                .is_none_or(|mode| self.minimized == (mode == super::WindowMode::Minimized)),
            "window mode contradicts minimized state"
        );
        Ok(())
    }
}

impl InputRequest {
    fn validate_pointer_gesture(&self, sample: super::PointerGestureSample) -> anyhow::Result<()> {
        if let Some(hit) = self.observe_root_drag {
            anyhow::ensure!(
                matches!(self.command, InputCommand::PointerMove { .. })
                    && !self.observe_root_resize
                    && hit < sample.press
                    && sample.press < self.id,
                "tagged motion requires a hit preceding the original press"
            );
        }
        if let Some(over) = sample.over {
            anyhow::ensure!(
                over.attachment != 0 && over.mapping_id != 0,
                "invalid destination mapping"
            );
            validate_image_point(over.point)?;
        }
        match self.command {
            InputCommand::Button { .. } | InputCommand::PointerMove { .. }
                if sample.press < self.id => {}
            InputCommand::BeginClick {
                mapping_id, point, ..
            }
            | InputCommand::Button {
                mapping_id,
                point,
                down: true,
                ..
            } => {
                anyhow::ensure!(
                    sample.press == self.id
                        && sample.over
                            == Some(super::MappedPointerPoint {
                                attachment: self.attachment,
                                mapping_id,
                                point,
                            }),
                    "gesture DOWN must start on the presented origin"
                );
            }
            _ => anyhow::bail!(
                "gesture requires an initial DOWN or a later button or motion on its press"
            ),
        }
        Ok(())
    }

    /// Bounds raw input without replacing the receiver's epoch/ownership checks.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.attachment != 0, "attachment must be nonzero");
        if let Some(sample) = self.gesture {
            self.validate_pointer_gesture(sample)?;
        }
        if let Some(hit) = self.observe_root_drag {
            anyhow::ensure!(
                hit < self.id
                    && matches!(
                        self.command,
                        InputCommand::BeginClick {
                            button: super::Button::Left,
                            ..
                        } | InputCommand::Button {
                            button: super::Button::Left,
                            down: true,
                            ..
                        } | InputCommand::PointerMove { .. }
                    ),
                "observed drag requires the matching earlier hit and pointer motion or left DOWN"
            );
        }
        if self.observe_root_resize {
            anyhow::ensure!(
                self.observe_root_drag.is_some()
                    && matches!(
                        self.command,
                        InputCommand::BeginClick {
                            button: super::Button::Left,
                            ..
                        } | InputCommand::Button {
                            button: super::Button::Left,
                            down: true,
                            ..
                        }
                    ),
                "observed resize requires an opted-in earlier hit and left DOWN"
            );
        }
        match &self.command {
            InputCommand::Text { epoch, command } => {
                anyhow::ensure!(*epoch != 0, "text requires a nonzero input epoch");
                command.validate()?;
            }
            InputCommand::Keyboard { sequence, events } => {
                anyhow::ensure!(
                    *sequence != 0 && !events.is_empty() && events.len() <= 256,
                    "invalid keyboard batch size/sequence"
                );
                for event in events {
                    match event {
                        KeyboardEvent::KeyboardReset { epoch } => {
                            anyhow::ensure!(*epoch != 0, "epoch must be nonzero")
                        }
                        KeyboardEvent::KeyEvent {
                            epoch,
                            key,
                            down,
                            repeat,
                            repeat_count,
                            ..
                        } => {
                            anyhow::ensure!(
                                *epoch != 0
                                    && *repeat_count != 0
                                    && (*down || (!repeat && *repeat_count == 1)),
                                "invalid key transition"
                            );
                            anyremote_input::validate_key_identity((*key).into())?;
                        }
                    }
                }
            }
            InputCommand::BeginClick {
                sequence,
                epoch,
                mapping_id,
                ..
            } => anyhow::ensure!(
                *sequence != 0 && *epoch != 0 && *mapping_id != 0,
                "begin-click sequence/epoch/mapping must be nonzero"
            ),
            InputCommand::PointerMove {
                epoch, mapping_id, ..
            }
            | InputCommand::Button {
                epoch, mapping_id, ..
            }
            | InputCommand::Wheel {
                epoch, mapping_id, ..
            } => anyhow::ensure!(
                *epoch != 0 && *mapping_id != 0,
                "pointer epoch/mapping must be nonzero"
            ),
            InputCommand::Hover { mapping_id, point } => {
                anyhow::ensure!(*mapping_id != 0, "hover mapping must be nonzero");
                validate_image_point(*point)?;
            }
            InputCommand::HoverWheel {
                mapping_id,
                point,
                delta,
                ..
            } => {
                anyhow::ensure!(*mapping_id != 0, "hover wheel mapping must be nonzero");
                anyhow::ensure!(*delta != 0, "hover wheel delta must be nonzero");
                validate_image_point(*point)?;
            }
            InputCommand::BeginPointer {
                sequence,
                epoch,
                mapping_id,
                device,
                contacts,
            } => {
                anyhow::ensure!(
                    *sequence != 0 && *epoch != 0 && *mapping_id != 0,
                    "begin-pointer sequence/epoch/mapping must be nonzero"
                );
                validate_pointer_contacts(*device, contacts)?;
            }
            InputCommand::PointerFrame {
                epoch,
                mapping_id,
                device,
                contacts,
            } => {
                anyhow::ensure!(
                    *epoch != 0 && *mapping_id != 0,
                    "pointer frame epoch/mapping must be nonzero"
                );
                validate_pointer_contacts(*device, contacts)?;
            }
            InputCommand::Release => (),
        }
        Ok(())
    }
}

fn validate_pointer_contacts(
    device: super::PointerDevice,
    contacts: &[super::PointerContact],
) -> anyhow::Result<()> {
    let max_contacts = match device {
        super::PointerDevice::Touch => 10,
        super::PointerDevice::Pen => 1,
    };
    anyhow::ensure!(
        !contacts.is_empty() && contacts.len() <= max_contacts,
        "invalid pointer contact count"
    );
    for (idx, contact) in contacts.iter().enumerate() {
        anyhow::ensure!(
            contacts[..idx].iter().all(|other| other.id != contact.id),
            "duplicate pointer contact ID in frame"
        );
        anyhow::ensure!(
            contact.point[0].abs() <= 16_384 && contact.point[1].abs() <= 16_384,
            "pointer contact coordinate out of bounds"
        );
        if let Some([w, h]) = contact.contact_size {
            anyhow::ensure!(
                (1..=512).contains(&w) && (1..=512).contains(&h),
                "pointer contact size out of bounds"
            );
        }
        if let Some(pressure) = contact.pressure {
            anyhow::ensure!(pressure <= 1024, "pointer pressure out of bounds");
        }
        if let Some([tx, ty]) = contact.tilt {
            anyhow::ensure!(
                (-90..=90).contains(&tx) && (-90..=90).contains(&ty),
                "pointer pen tilt out of bounds"
            );
        }
        if let Some(rotation) = contact.rotation {
            anyhow::ensure!(rotation < 360, "pointer pen rotation out of bounds");
        }
        anyhow::ensure!(contact.pen_flags & !0x7 == 0, "invalid pointer pen flags");
    }
    Ok(())
}

impl InputSnapshot {
    /// Check bounded native ownership before applying a received snapshot.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.keyboard.pressed.len() <= 256 && self.buttons.len() <= 5,
            "input ownership exceeds native bounds"
        );
        anyhow::ensure!(
            !self.keyboard.synchronized || self.keyboard.epoch != 0,
            "synchronized input requires a nonzero epoch"
        );
        for (index, key) in self.keyboard.pressed.iter().enumerate() {
            anyremote_input::validate_key_identity((*key).into())?;
            anyhow::ensure!(
                !self.keyboard.pressed[..index].contains(key),
                "duplicate owned key"
            );
        }
        for (index, button) in self.buttons.iter().enumerate() {
            anyhow::ensure!(
                !self.buttons[..index].contains(button),
                "duplicate owned button"
            );
        }
        Ok(())
    }
}

fn validate_cleanup(state: &InputSnapshot, cleanup: Option<&CleanupResult>) -> anyhow::Result<()> {
    state.validate()?;
    if let Some(cleanup) = cleanup {
        anyhow::ensure!(
            !state.keyboard.synchronized,
            "attempted cleanup must invalidate synchronization"
        );
        if matches!(cleanup, CleanupResult::Complete) {
            anyhow::ensure!(
                state.keyboard.pressed.is_empty() && state.buttons.is_empty(),
                "completed cleanup cannot retain native ownership"
            );
        }
    }
    Ok(())
}

impl ServerEvent {
    /// Validate result contracts before an application changes local state.
    /// Native cleanup/lease truth remains the host's responsibility; this checks
    /// that a wire result does not contradict its own observed state.
    pub fn validate(&self) -> anyhow::Result<()> {
        match self {
            Self::InputDesktopChanged { revision, .. } | Self::InputDesktopReady { revision } => {
                anyhow::ensure!(*revision != 0, "missing input desktop revision")
            }
            Self::Welcome {
                version,
                session_id,
                connection_id,
                app_audio,
                app_audio_opus10,
                microphone,
                microphone_session,
                video_codecs,
                host_version,
                host_build,
                ..
            } => {
                anyhow::ensure!(
                    *version == super::PROTOCOL_VERSION,
                    "protocol version mismatch: host v{version}, client v{}",
                    super::PROTOCOL_VERSION
                );
                anyhow::ensure!(
                    *session_id != 0 && *connection_id != 0,
                    "invalid session welcome or protocol version"
                );
                if let Some(ver) = host_version {
                    anyhow::ensure!(
                        !ver.is_empty() && ver.len() <= 64 && !ver.chars().any(char::is_control),
                        "invalid host version in welcome"
                    );
                }
                if let Some(build) = host_build {
                    anyhow::ensure!(
                        !build.is_empty()
                            && build.len() <= 128
                            && !build.chars().any(char::is_control),
                        "invalid host build in welcome"
                    );
                }
                anyhow::ensure!(
                    !app_audio_opus10 || *app_audio,
                    "APP audio profile without playback capability"
                );
                anyhow::ensure!(
                    !microphone_session || *microphone,
                    "session microphone without microphone capability"
                );
                anyhow::ensure!(
                    video_codecs.len() <= 8,
                    "advertised video codec count exceeds limit"
                );
                for (index, codec) in video_codecs.iter().enumerate() {
                    anyhow::ensure!(
                        !video_codecs[..index].contains(codec),
                        "duplicate advertised video codec"
                    );
                }
            }
            Self::SessionMicrophoneStarted { generation, .. }
            | Self::SessionMicrophoneStopped { generation, .. } => {
                anyhow::ensure!(*generation != 0, "invalid session microphone generation");
            }
            Self::MicrophoneDemand { .. } => {}
            Self::MicrophoneStarted {
                attachment,
                generation,
                ..
            }
            | Self::MicrophoneStopped {
                attachment,
                generation,
                ..
            }
            | Self::AppAudioStarted {
                attachment,
                generation,
                ..
            }
            | Self::AppAudioStopped {
                attachment,
                generation,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0 && *generation != 0,
                    "invalid APP audio lifetime"
                );
            }
            Self::WindowViewport {
                attachment,
                size,
                window_dpi,
                monitor_dpi,
                min_mapping_id,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0
                        && *min_mapping_id != 0
                        && size.iter().all(|n| (1..=16384).contains(n)),
                    "invalid measured viewport or mapping floor"
                );
                validate_viewport_dpi(*window_dpi)?;
                validate_viewport_dpi(*monitor_dpi)?;
            }
            Self::MappedWindowLayout {
                generation,
                anchor,
                windows,
                ..
            } => {
                validate_mapped_window_layout(*generation, *anchor, windows)?;
            }
            Self::WindowCloseRequested { attachment, .. } => {
                anyhow::ensure!(*attachment != 0, "missing close attachment")
            }
            Self::CatalogWindowCloseRequested { window_id, .. } => {
                anyhow::ensure!(*window_id != 0, "window ID must be nonzero")
            }
            Self::WindowModeResult {
                attachment,
                generation,
                ..
            } => anyhow::ensure!(
                *attachment != 0 && *generation != 0,
                "invalid window mode attachment or generation"
            ),
            Self::WindowHitTest {
                attachment,
                mapping_id,
                window_id,
                point,
                supports_root_drag,
                supports_ordered_release,
                supports_source_landing,
                presented_landings,
                layout_generation,
                preserves_drag_modifiers,
                hit,
                ..
            } => {
                validate_hit_test(*attachment, *mapping_id, *window_id, *point)?;
                anyhow::ensure!(
                    !*supports_root_drag || *hit == super::WindowHit::Client,
                    "drag observation requires a client-area hit"
                );
                anyhow::ensure!(
                    !*supports_ordered_release || *supports_root_drag,
                    "ordered release requires a source-observed press"
                );
                anyhow::ensure!(
                    !*supports_source_landing || *supports_ordered_release,
                    "source landing requires ordered release on this press"
                );
                anyhow::ensure!(
                    !*presented_landings || *supports_source_landing,
                    "presented landing requires a source landing offer"
                );
                anyhow::ensure!(
                    layout_generation
                        .is_none_or(|generation| generation != 0 && *supports_source_landing),
                    "layout landing requires a nonzero generation and source landing on this press"
                );
                anyhow::ensure!(
                    !*preserves_drag_modifiers || *supports_ordered_release,
                    "drag modifiers require ordered release on this press"
                );
            }
            Self::Launchers { launchers, .. } => {
                anyhow::ensure!(launchers.len() <= 64, "launcher count exceeds limit");
                for (index, launcher) in launchers.iter().enumerate() {
                    launcher.validate()?;
                    anyhow::ensure!(
                        !launchers[..index]
                            .iter()
                            .any(|other| other.id == launcher.id),
                        "duplicate launcher identity"
                    );
                }
            }
            Self::LauncherIcon {
                launcher_id: id,
                image,
                ..
            } => {
                launcher_id(id)?;
                if let Some(image) = image {
                    image.validate_icon()?;
                }
            }
            Self::ApplicationSearchResults { applications, .. } => {
                anyhow::ensure!(
                    applications.len() <= 32,
                    "application search count exceeds limit"
                );
                for (index, application) in applications.iter().enumerate() {
                    application.validate()?;
                    anyhow::ensure!(
                        !applications[..index]
                            .iter()
                            .any(|other| other.id == application.id),
                        "duplicate application search identity"
                    );
                }
            }
            Self::Apps { apps, .. } => {
                anyhow::ensure!(apps.len() <= 64, "APP count exceeds limit");
                for (index, app) in apps.iter().enumerate() {
                    app.validate()?;
                    anyhow::ensure!(
                        !apps[..index].iter().any(|other| other.app_id == app.app_id),
                        "duplicate APP identity"
                    );
                }
            }
            Self::AppLaunched { app, .. }
            | Self::AppCloseRequested { app, .. }
            | Self::AppChanged { app } => app.validate()?,
            Self::AppExited { app_id, .. } => {
                anyhow::ensure!(*app_id != 0, "APP ID must be nonzero")
            }
            Self::WindowsSessionStatus { status, .. } | Self::WindowsSessionChanged { status } => {
                status.validate()?
            }
            Self::LocalReturnRequested { status, .. } => {
                status.validate()?;
                anyhow::ensure!(
                    status.state != WindowsSessionState::RemoteAllowed,
                    "accepted local return must already deny remote authority"
                );
            }
            Self::TextResult {
                attachment,
                generation,
                outcome,
                cleanup,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0 && *generation != Some(0),
                    "invalid text result identity"
                );
                match outcome {
                    Ok(reply) => {
                        anyhow::ensure!(
                            generation.is_some(),
                            "native text reply requires a generation"
                        );
                        reply.validate()?;
                        anyhow::ensure!(
                            !matches!(cleanup, Some(CleanupResult::Complete))
                                || reply.context.composition.is_none(),
                            "completed text cleanup retains composition ownership"
                        );
                    }
                    Err(failure) => failure.validate()?,
                }
                anyhow::ensure!(
                    cleanup.is_none() || generation.is_some(),
                    "text cleanup requires a generation"
                );
            }
            Self::TextContext {
                attachment,
                generation,
                window_id,
                context,
                geometry,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0 && *generation != 0 && *window_id != 0,
                    "invalid text context identity"
                );
                context.validate()?;
                anyhow::ensure!(
                    geometry.dpi != 0
                        && [geometry.window, geometry.client]
                            .iter()
                            .all(|r| r[0] <= r[2] && r[1] <= r[3]),
                    "invalid native text geometry"
                );
            }
            Self::TextState {
                attachment,
                generation,
                ..
            } => {
                anyhow::ensure!(
                    *attachment != 0 && *generation != 0,
                    "invalid text cleanup identity"
                );
            }
            Self::WindowAsset {
                window_id, asset, ..
            } => {
                anyhow::ensure!(*window_id != 0, "window ID must be nonzero");
                asset.validate()?;
            }
            Self::WindowAssetChanged { window_id, .. } => {
                anyhow::ensure!(*window_id != 0, "window ID must be nonzero");
            }
            Self::Windows { windows, .. } => {
                for window in windows {
                    window.validate()?;
                }
            }
            Self::Displays { displays, .. } | Self::DisplaysChanged { displays } => {
                anyhow::ensure!(displays.len() <= 64, "display count exceeds limit");
                for (index, display) in displays.iter().enumerate() {
                    display.validate()?;
                    anyhow::ensure!(
                        !displays[..index]
                            .iter()
                            .any(|other| other.display_id == display.display_id),
                        "duplicate display identity"
                    );
                }
            }
            Self::WindowOpened { window } => window.validate()?,
            Self::WindowChanged {
                window,
                root_translation,
            } => {
                window.validate()?;
                if let Some(tag) = root_translation {
                    anyhow::ensure!(
                        tag.attachment != 0
                            && window.role == super::WindowRole::Independent
                            && window.visible
                            && window.foreground
                            && window.enabled
                            && window.mode != Some(super::WindowMode::Maximized)
                            && !window.minimized,
                        "invalid root translation observation"
                    );
                }
            }
            Self::WindowClosed { window_id } | Self::WindowAttention { window_id } => {
                anyhow::ensure!(*window_id != 0, "window identity must be nonzero")
            }
            Self::AppClosed { app_id } => {
                anyhow::ensure!(*app_id != 0, "APP identity must be nonzero")
            }
            Self::Attached {
                attachment, view, ..
            } => {
                view.validate()?;
                attachment.target.validate()?;
                anyhow::ensure!(
                    attachment.id != 0
                        && attachment.connection_id != 0
                        && attachment.target == view.target(),
                    "attachment and view identities differ"
                );
            }
            Self::Mapping {
                attachment,
                mapping_id,
                mapping,
                size,
                root_drag,
                root_resize,
            } => {
                anyhow::ensure!(
                    *attachment != 0
                        && *mapping_id != 0
                        && size.iter().all(|n| *n > 0 && *n <= 16384),
                    "invalid mapping identity or extent"
                );
                mapping.validate(*size)?;
                anyhow::ensure!(
                    root_drag.is_none() || root_resize.is_none(),
                    "observed move and resize are mutually exclusive"
                );
                if root_drag.is_some() || root_resize.is_some() {
                    anyhow::ensure!(mapping.window().is_some_and(|(root,_,surfaces)|matches!(surfaces,[s] if s.window_id==root && s.enabled && s.foreground)), "observed move or resize requires a single active root");
                }
            }
            Self::Activation {
                attachment,
                outcome,
                window,
                ..
            } => {
                window.validate()?;
                anyhow::ensure!(
                    *attachment != 0 && window.window_id != 0,
                    "activation requires an attachment and window"
                );
                anyhow::ensure!(
                    (matches!(outcome, ActivationOutcome::Foreground)) == window.foreground,
                    "activation outcome contradicts observed foreground state"
                );
            }
            Self::InputResult {
                attachment,
                sequence,
                outcome,
                state,
                cleanup,
                ..
            } => {
                anyhow::ensure!(*sequence != Some(0), "input sequence must be nonzero");
                if matches!(outcome, InputOutcome::Accepted) {
                    anyhow::ensure!(state.is_some(), "accepted input requires post-state");
                    anyhow::ensure!(
                        !matches!(cleanup, Some(CleanupResult::Pending { .. })),
                        "accepted input cannot leave failed cleanup"
                    );
                }
                if let Some(state) = state {
                    anyhow::ensure!(*attachment != 0, "owned input state requires an attachment");
                    validate_cleanup(state, cleanup.as_ref())?;
                } else {
                    anyhow::ensure!(cleanup.is_none(), "cleanup requires an owned post-state");
                }
            }
            Self::InputState {
                attachment,
                state,
                cleanup,
                resume_after_mapping,
            } => {
                anyhow::ensure!(*attachment != 0, "input state requires an attachment");
                validate_cleanup(state, cleanup.as_ref())?;
                anyhow::ensure!(
                    resume_after_mapping.is_none()
                        || matches!(cleanup, Some(CleanupResult::Complete)),
                    "resume mapping barrier requires completed cleanup"
                );
            }
            Self::Detached { attachment, .. }
            | Self::AttachmentRetired { attachment, .. }
            | Self::ViewSelected { attachment, .. } => {
                anyhow::ensure!(*attachment != 0, "retirement requires an attachment");
            }
            Self::Status { status, .. } => {
                anyhow::ensure!(status.session_id != 0, "session identity must be nonzero");
                if let Some(selected) = status.selected_attachment {
                    anyhow::ensure!(
                        status.attachments.iter().any(|a| a.id == selected),
                        "selected attachment is not live"
                    );
                }
            }
            Self::ViewSelectionChanged {
                selected_attachment,
            } => {
                anyhow::ensure!(
                    *selected_attachment != Some(0),
                    "selected attachment must be nonzero"
                );
            }
            Self::TrayIcons { icons, .. } | Self::TrayIconsChanged { icons } => {
                anyhow::ensure!(icons.len() <= 64, "tray icon count exceeds limit");
                for (index, icon) in icons.iter().enumerate() {
                    icon.validate()?;
                    anyhow::ensure!(
                        !icons[..index]
                            .iter()
                            .any(|other| other.icon_id == icon.icon_id),
                        "duplicate tray icon identity"
                    );
                }
            }
            Self::TrayIconActivated { icon_id, .. } => tray_icon_id(icon_id)?,
            Self::MediaControlsWatchSet { controls, .. }
            | Self::MediaControlsChanged { controls } => {
                anyhow::ensure!(controls.len() <= 64, "media controls count exceeds limit");
                for (index, item) in controls.iter().enumerate() {
                    anyhow::ensure!(
                        item.window_id != 0,
                        "media controls window ID must be nonzero"
                    );
                    anyhow::ensure!(
                        !controls[..index]
                            .iter()
                            .any(|other| other.window_id == item.window_id),
                        "duplicate media controls window identity"
                    );
                    for text in [&item.title, &item.artist].into_iter().flatten() {
                        anyhow::ensure!(
                            text.chars().count() <= 256 && !text.contains('\0'),
                            "invalid media control metadata text"
                        );
                    }
                }
            }
            Self::MediaControlInvoked { window_id, .. } => {
                anyhow::ensure!(*window_id != 0, "media control window ID must be nonzero");
            }
            Self::CursorChanged { shape, .. } => validate_cursor_shape(shape)?,
            _ => (),
        }
        Ok(())
    }
}

fn validate_cursor_shape(shape: &CursorShape) -> anyhow::Result<()> {
    let CursorShape::Custom {
        size: [w, h],
        hotspot: [hx, hy],
        masked,
        color,
        mask,
    } = shape
    else {
        return Ok(());
    };
    anyhow::ensure!(
        (1..=64).contains(w) && (1..=64).contains(h),
        "custom cursor dimensions out of bounds"
    );
    anyhow::ensure!(*hx < *w && *hy < *h, "custom cursor hotspot out of bounds");
    let pixels = (*w as usize) * (*h as usize);
    let stride = (*w as usize).div_ceil(16) * 2;
    let mask_plane = stride * (*h as usize);
    if color.is_empty() {
        anyhow::ensure!(
            *masked && mask.len() == mask_plane * 2,
            "invalid monochrome custom cursor planes"
        );
    } else {
        let expected_mask = if *masked { mask_plane } else { 0 };
        anyhow::ensure!(
            color.len() == pixels * 4 && mask.len() == expected_mask,
            "invalid color custom cursor planes"
        );
    }
    Ok(())
}

#[cfg(test)]
mod capacity_tests {
    use super::super::{
        Command, ControlRequest, MAX_MAPPED_WINDOWS, MAX_WORKSPACE_MONITORS,
        MappedWindowLayoutEntry, RequestId, ViewerWorkspace, WorkspaceMonitor,
    };

    #[test]
    fn layout_and_workspace_accept_expanded_window_and_monitor_capacities() {
        let monitors: Vec<WorkspaceMonitor> = (0..MAX_WORKSPACE_MONITORS)
            .map(|i| {
                let left = (i as i32) * 1920;
                WorkspaceMonitor {
                    bounds: [left, 0, left + 1920, 1080],
                    work: [left, 0, left + 1920, 1040],
                    dpi: 96,
                }
            })
            .collect();
        let workspace = ViewerWorkspace {
            monitors,
            anchor_origin: [0, 0],
        };
        workspace.validate().unwrap();

        let mut too_many_monitors = workspace.clone();
        let extra_left = (MAX_WORKSPACE_MONITORS as i32) * 1920;
        too_many_monitors.monitors.push(WorkspaceMonitor {
            bounds: [extra_left, 0, extra_left + 1920, 1080],
            work: [extra_left, 0, extra_left + 1920, 1040],
            dpi: 96,
        });
        assert!(too_many_monitors.validate().is_err());

        let windows: Vec<MappedWindowLayoutEntry> = (0..MAX_MAPPED_WINDOWS)
            .map(|i| MappedWindowLayoutEntry {
                attachment: (i as u64) + 1,
                mapping_id: (i as u64) + 100,
                origin: [(i as i32) * 120, 0],
                size: [400, 300],
            })
            .collect();
        ControlRequest {
            id: RequestId::new(1).unwrap(),
            command: Command::SetMappedWindowLayout {
                generation: 1,
                anchor: 1,
                windows: windows.clone(),
                workspace: Some(workspace),
            },
        }
        .validate()
        .unwrap();

        let mut too_many_windows = windows;
        too_many_windows.push(MappedWindowLayoutEntry {
            attachment: (MAX_MAPPED_WINDOWS as u64) + 1,
            mapping_id: 999,
            origin: [2400, 0],
            size: [400, 300],
        });
        assert!(
            ControlRequest {
                id: RequestId::new(2).unwrap(),
                command: Command::SetMappedWindowLayout {
                    generation: 2,
                    anchor: 1,
                    windows: too_many_windows,
                    workspace: None,
                },
            }
            .validate()
            .is_err()
        );
    }
}
