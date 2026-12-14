//! The Wayland desktop portal: one "share your screen" question that gives the picture and, if
//! the teacher allows it, the pointer (for touches on the board).

use std::os::fd::OwnedFd;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::PersistMode;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use super::touch::{Move, Pointer};

/// Linux input event codes of the mouse buttons.
const LEFT: i32 = 0x110;
const RIGHT: i32 = 0x111;

pub struct Session {
    pub node: u32,
    pub fd: OwnedFd,
    pub size: (u32, u32),
    /// Dropping the last sender ends the portal session.
    moves: UnboundedSender<Move>,
    control: bool,
}

impl Session {
    /// Blocks until the teacher answered, at most two minutes.
    pub fn open() -> Result<Self> {
        super::media::available()?;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (moves, mut incoming) = unbounded_channel::<Move>();
        std::thread::Builder::new()
            .name("cast-portal".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let token = crate::config::dir().map(|d| d.join("cast-token"));
                    let opened: Result<_> = async {
                        let desktop = RemoteDesktop::new().await.context("PORTAL")?;
                        let screen = Screencast::new().await.context("PORTAL")?;
                        let session = desktop.create_session().await.context("PORTAL")?;
                        let saved = token.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
                        desktop
                            .select_devices(
                                &session,
                                DeviceType::Pointer.into(),
                                saved.as_deref().map(str::trim).filter(|t| !t.is_empty()),
                                PersistMode::ExplicitlyRevoked,
                            )
                            .await
                            .context("PORTAL")?;
                        screen
                            .select_sources(
                                &session,
                                CursorMode::Embedded,
                                SourceType::Monitor.into(),
                                false,
                                None,
                                PersistMode::DoNot,
                            )
                            .await
                            .context("PORTAL")?;
                        let granted = desktop
                            .start(&session, None)
                            .await
                            .context("PORTAL")?
                            .response()
                            .map_err(|_| anyhow!("CAST_DENIED"))?;
                        if let (Some(t), Some(path)) = (granted.restore_token(), &token) {
                            let _ = std::fs::write(path, t);
                        }
                        let stream = granted
                            .streams()
                            .and_then(|s| s.first())
                            .ok_or_else(|| anyhow!("CAST_DENIED"))?;
                        let node = stream.pipe_wire_node_id();
                        let size = stream
                            .size()
                            .map_or((1920, 1080), |(w, h)| (w.max(1) as u32, h.max(1) as u32));
                        let control = granted.devices().contains(DeviceType::Pointer);
                        let fd = screen
                            .open_pipe_wire_remote(&session)
                            .await
                            .context("PORTAL")?;
                        Ok((desktop, session, node, fd, size, control))
                    }
                    .await;
                    let (desktop, session, node, fd, size, control) = match opened {
                        Ok(o) => o,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok((node, fd, size, control)));
                    let button = |down| {
                        if down {
                            KeyState::Pressed
                        } else {
                            KeyState::Released
                        }
                    };
                    while let Some(m) = incoming.recv().await {
                        let done = match m {
                            Move::To(x, y) => {
                                desktop
                                    .notify_pointer_motion_absolute(
                                        &session,
                                        node,
                                        f64::from(x) * f64::from(size.0 - 1),
                                        f64::from(y) * f64::from(size.1 - 1),
                                    )
                                    .await
                            }
                            Move::Left(down) => {
                                desktop
                                    .notify_pointer_button(&session, LEFT, button(down))
                                    .await
                            }
                            Move::Right(down) => {
                                desktop
                                    .notify_pointer_button(&session, RIGHT, button(down))
                                    .await
                            }
                            Move::Scroll(dx, dy) => {
                                desktop
                                    .notify_pointer_axis(
                                        &session,
                                        f64::from(dx) * f64::from(size.0),
                                        f64::from(dy) * f64::from(size.1),
                                        false,
                                    )
                                    .await
                            }
                        };
                        if let Err(e) = done {
                            tracing::warn!("cast touch: {e}");
                        }
                    }
                    let _ = session.close().await;
                });
            })?;
        let (node, fd, size, control) = ready_rx
            .recv_timeout(Duration::from_secs(120))
            .map_err(|_| anyhow!("CAST_TIMEOUT"))??;
        Ok(Self {
            node,
            fd,
            size,
            moves,
            control,
        })
    }

    #[allow(clippy::type_complexity)]
    pub fn pointer(&self) -> Option<Box<dyn Fn() -> Option<Pointer> + Send>> {
        let moves = self.moves.clone();
        self.control.then(|| {
            Box::new(move || {
                let to = moves.clone();
                Some(Box::new(move |m: Move| {
                    let _ = to.send(m);
                }) as Pointer)
            }) as Box<dyn Fn() -> Option<Pointer> + Send>
        })
    }
}
