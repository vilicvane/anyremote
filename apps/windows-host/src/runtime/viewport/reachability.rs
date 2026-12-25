//! A real first press can hit a captured client pixel outside every monitor.
//! Reject the unwritten click. Translate once and wait for its real capture.
use super::*;
use anyremote_windows_control::{ControlError, ControlFailure, Error};

pub(in crate::runtime) fn unreachable_press(
    error: &anyhow::Error,
    command: &InputCommand,
) -> Option<(u64, [i32; 2])> {
    let ControlError {
        cause: ControlFailure::Native(Error::OffscreenPress),
        cleanup: None,
    } = error.downcast_ref::<ControlError>()?
    else {
        return None;
    };
    match command {
        InputCommand::Button {
            down: true,
            mapping_id,
            point,
            ..
        }
        | InputCommand::BeginClick {
            mapping_id, point, ..
        } => Some((*mapping_id, *point)),
        _ => None,
    }
}

impl Runtime {
    pub(in crate::runtime) fn fit_unreachable_press(
        &mut self,
        connection: u64,
        attachment: u64,
        mapping: u64,
        point: [i32; 2],
    ) -> Result<()> {
        ensure!(!self.viewport.busy(), "viewport changed during press");
        self.require_observed()?;
        self.require_selected(connection, attachment)?;
        let permit = self.authority.mode_permit(false)?;
        let active = self.active.as_ref().context("attachment retired")?;
        let view = active.view.window()?;
        // hit_point checks the same published frame, the entire authorized
        // family, its topmost surface at the point, and the original root.
        let (before, point) = view.stream.hit_point(mapping, point)?;
        if self.viewport.source.is_none() {
            self.viewport.source = Some(Source::capture(&view.target, self.thread_id, false)?);
        }
        let source = self.viewport.source.as_mut().expect("retained source");
        ensure!(
            source.target.id() == before.id && !source.frozen && !source.retiring,
            "press placement source changed"
        );
        let (dpi, area) = match &mut source.display {
            Some(display) => display.observe_viewport(&self.authority, &source.target)?,
            None => (
                native::monitor_dpi(&source.target)?,
                native::WorkArea::for_window(&source.target)?,
            ),
        };
        let plan = native::ResizePlan::for_offscreen_press(&before, point, area)?;
        source.modes.before_update(
            &source.target,
            source.display.is_none() && !source.route.owns_connector(),
        )?;
        source.placement.begin_update()?;
        if source.placement.prepare_resize_plan(&plan)? == ResizePreparation::PreservedExternal {
            source.modes.preserve_external();
            return Ok(());
        }
        let deadline = Instant::now() + CHANGE_TIMEOUT;
        if let Err(error) = source
            .resize
            .fit_press(&source.target, plan, deadline, permit)
        {
            source.placement.cancel_resize();
            return Err(error);
        }
        self.viewport.retry = None;
        self.viewport.request = Some(Request {
            connection,
            id: None,
            attachment,
            size: plan.client,
            initial_fixed: Some(false),
            dpi: None,
            observed_dpi: Some(dpi),
            cleanup_wait: None,
            deadline,
            hopped: false,
            topology_extended: false,
            scale_changed: false,
            stage: Stage::Resizing(None, dpi),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_session::Button;

    #[test]
    fn only_an_unwritten_initial_press_outside_every_display_can_request_placement() {
        let down = InputCommand::Button {
            epoch: 1,
            mapping_id: 7,
            point: [8, 9],
            button: Button::Left,
            down: true,
        };
        let begin = InputCommand::BeginClick {
            sequence: 2,
            epoch: 2,
            mapping_id: 7,
            point: [8, 9],
            button: Button::Left,
        };
        let failure = |native| {
            anyhow::Error::new(ControlError {
                cause: ControlFailure::Native(native),
                cleanup: None,
            })
        };
        let offscreen = failure(Error::OffscreenPress);
        for command in [&down, &begin] {
            assert_eq!(unreachable_press(&offscreen, command), Some((7, [8, 9])));
            for rejected in [
                Error::OutsideTarget,
                Error::StaleGeometry,
                Error::ForeignInput(1),
                Error::WrongDesktop,
                Error::StaleInput,
                Error::NotForeground,
            ] {
                assert_eq!(unreachable_press(&failure(rejected), command), None);
            }
        }
        for command in [
            InputCommand::Button {
                epoch: 1,
                mapping_id: 7,
                point: [8, 9],
                button: Button::Left,
                down: false,
            },
            InputCommand::PointerMove {
                epoch: 1,
                mapping_id: 7,
                point: [8, 9],
            },
            InputCommand::Release,
        ] {
            assert_eq!(unreachable_press(&offscreen, &command), None);
        }
    }
}
