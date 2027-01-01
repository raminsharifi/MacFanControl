use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::fan::{self, Fan, FanMode};
use crate::smc::{Smc, SmcError};

pub enum Cmd {
    SetTarget { index: usize, rpm: f32 },
    SetAuto { index: usize },
    AllAuto,
    QuitRestore,
    QuitKeep,
}

pub enum Note {
    Info(String),
    Error { index: Option<usize>, text: String },
    Applied,
}

#[derive(Clone, Copy, PartialEq)]
enum Desired {
    Untouched,
    Auto,
    Releasing,
    Manual(f32),
}

enum WErr {
    Interrupted,
    Msg(String),
}

const SUDO_MSG: &str = "permission denied — restart with: sudo macfan";
const MODE_RETRIES: u32 = 300;
const MODE_RETRY_DELAY: Duration = Duration::from_millis(100);
const FTST_RETRIES: u32 = 100;
const TG_RETRIES: u32 = 10;
const WRITE_RETRY_DELAY: Duration = Duration::from_millis(50);

// Release is a barrier in the command stream. Its interrupt is visible before
// the worker reaches it, including during an unlock or a retry.
enum Request {
    Command(Cmd),
    Release,
}

pub struct Controller {
    tx: Option<Sender<Request>>,
    pub rx: Receiver<Note>,
    interrupts: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn spawn(fans: Vec<Fan>) -> Result<Controller, SmcError> {
        Ok(Self::with_smc(fans, Smc::open()?))
    }

    fn with_smc(fans: Vec<Fan>, smc: Smc) -> Controller {
        let interrupts = Arc::new(AtomicUsize::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (note_tx, note_rx) = mpsc::channel();
        let worker_interrupts = interrupts.clone();
        let handle = thread::spawn(move || {
            Worker {
                smc,
                desired: vec![Desired::Untouched; fans.len()],
                fans,
                notes: note_tx,
                interrupts: worker_interrupts,
                ftst_held: false,
                keep: false,
            }
            .run(cmd_rx)
        });
        Controller {
            tx: Some(cmd_tx),
            rx: note_rx,
            interrupts,
            handle: Some(handle),
        }
    }

    /// Cancel pending writes and hand back only fans this worker touched.
    /// Unlike explicit AllAuto, a successful handoff stops reasserting modes.
    pub fn release(&self) {
        if let Some(tx) = &self.tx {
            // Count barriers so two quick pauses cannot clear each other's interrupt.
            self.interrupts.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(Request::Release);
        }
    }

    pub fn send(&self, cmd: Cmd) {
        if matches!(cmd, Cmd::QuitRestore | Cmd::QuitKeep) {
            self.interrupts.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(Request::Command(cmd));
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.interrupts.fetch_add(1, Ordering::Relaxed);
        drop(self.tx.take());
        if let Some(handle) = self.handle.take()
            && let Err(payload) = handle.join()
        {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            eprintln!("macfan: fan control thread panicked: {msg}");
        }
    }
}

struct Worker {
    smc: Smc,
    fans: Vec<Fan>,
    desired: Vec<Desired>,
    notes: Sender<Note>,
    interrupts: Arc<AtomicUsize>,
    ftst_held: bool,
    keep: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !self.keep {
            self.restore_all();
        }
    }
}

impl Worker {
    fn run(mut self, cmds: Receiver<Request>) {
        loop {
            match cmds.recv_timeout(Duration::from_secs(2)) {
                Ok(Request::Command(Cmd::QuitKeep)) => {
                    self.keep = true;
                    return;
                }
                Ok(Request::Command(Cmd::QuitRestore)) | Err(RecvTimeoutError::Disconnected) => {
                    return;
                }
                Ok(Request::Release) => {
                    self.interrupts.fetch_sub(1, Ordering::Relaxed);
                    self.restore_all();
                }
                Ok(Request::Command(cmd)) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => self.reassert(),
            }
        }
    }

    fn interrupted(&self) -> bool {
        self.interrupts.load(Ordering::Relaxed) != 0
    }

    fn wait(&self, d: Duration) -> bool {
        let deadline = Instant::now() + d;
        loop {
            if self.interrupted() {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    fn info(&self, msg: impl Into<String>) {
        let _ = self.notes.send(Note::Info(msg.into()));
    }

    fn handle(&mut self, cmd: Cmd) {
        let index = match &cmd {
            Cmd::SetTarget { index, .. } | Cmd::SetAuto { index } => Some(*index),
            _ => None,
        };
        let result = match cmd {
            Cmd::SetTarget { index, rpm } => self.set_target(index, rpm),
            Cmd::SetAuto { index } => self.set_auto(index),
            Cmd::AllAuto => self.all_auto(),
            Cmd::QuitRestore | Cmd::QuitKeep => Ok(()),
        };
        match result {
            Ok(()) => {
                let _ = self.notes.send(Note::Applied);
            }
            Err(WErr::Interrupted) => {}
            Err(WErr::Msg(text)) => {
                let _ = self.notes.send(Note::Error { index, text });
            }
        }
    }

    fn set_target(&mut self, index: usize, rpm: f32) -> Result<(), WErr> {
        if self.interrupted() {
            return Err(WErr::Interrupted);
        }
        let fan = &self.fans[index];
        let rpm = rpm.clamp(fan.min.max(0.0), fan.max);
        if fan::read_mode(&self.smc, fan) == FanMode::Manual {
            // Another tool may own this fan. Claim it only if our write lands.
            self.write_tg(index, rpm)?;
            self.desired[index] = Desired::Manual(rpm);
            return Ok(());
        }
        self.engage_manual(index)?;
        // The mode write alone makes us responsible, even if the target fails.
        self.desired[index] = Desired::Manual(rpm);
        self.write_tg(index, rpm)
    }

    fn set_auto(&mut self, index: usize) -> Result<(), WErr> {
        if self.interrupted() {
            return Err(WErr::Interrupted);
        }
        self.desired[index] = Desired::Auto;
        fan_to_auto(&self.smc, &self.fans[index]).map_err(|e| werr(&e, "disable manual mode"))?;
        self.maybe_release_ftst();
        Ok(())
    }

    fn all_auto(&mut self) -> Result<(), WErr> {
        let mut problems = Vec::new();
        for index in 0..self.fans.len() {
            match self.set_auto(index) {
                Ok(()) => {}
                Err(WErr::Interrupted) => return Err(WErr::Interrupted),
                Err(WErr::Msg(m)) => problems.push(format!("{}: {m}", self.fans[index].name)),
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(WErr::Msg(problems.join("; ")))
        }
    }

    fn engage_manual(&mut self, index: usize) -> Result<(), WErr> {
        if self.interrupted() {
            return Err(WErr::Interrupted);
        }
        match fan::write_mode(&self.smc, &self.fans[index], true) {
            Ok(()) => Ok(()),
            Err(SmcError::NotPrivileged) => Err(WErr::Msg(SUDO_MSG.into())),
            Err(first) => {
                if !self.smc.exists("Ftst") {
                    return Err(werr(&first, "enable manual mode"));
                }
                self.info("unlocking fan control from thermal manager (takes 3–6s)…");
                self.write_retry("Ftst", &[1], FTST_RETRIES)
                    .map_err(|e| werr(&e, "unlock (Ftst)"))?;
                self.ftst_held = true;
                if !self.wait(Duration::from_secs(3)) {
                    return Err(WErr::Interrupted);
                }
                for attempt in 0..MODE_RETRIES {
                    if self.interrupted() {
                        return Err(WErr::Interrupted);
                    }
                    match fan::write_mode(&self.smc, &self.fans[index], true) {
                        Ok(()) => return Ok(()),
                        Err(e) if attempt + 1 == MODE_RETRIES => {
                            return Err(werr(&e, "enable manual mode after unlock"));
                        }
                        Err(_) => {
                            if !self.wait(MODE_RETRY_DELAY) {
                                return Err(WErr::Interrupted);
                            }
                        }
                    }
                }
                unreachable!()
            }
        }
    }

    fn write_tg(&self, index: usize, rpm: f32) -> Result<(), WErr> {
        let key = fan::tg_key(&self.fans[index]);
        let data = fan::encode_rpm(&self.smc, &key, rpm).map_err(|e| werr(&e, "encode target"))?;
        self.write_retry(&key, &data, TG_RETRIES)
            .map_err(|e| werr(&e, "set target speed"))
    }

    fn write_retry(&self, key: &str, data: &[u8], attempts: u32) -> Result<(), SmcError> {
        retry_write(&self.smc, key, data, attempts, || self.interrupted())
    }

    fn maybe_release_ftst(&mut self) {
        if !self.ftst_held {
            return;
        }
        if self
            .desired
            .iter()
            .any(|d| matches!(d, Desired::Manual(_) | Desired::Releasing))
            || self
                .fans
                .iter()
                .any(|f| fan::read_mode(&self.smc, f) == FanMode::Manual)
        {
            return;
        }
        match self.smc.write("Ftst", &[0]) {
            Ok(()) => self.ftst_held = false,
            Err(e) => self.report_restore_error(format!("could not release Ftst: {e}")),
        }
    }

    fn reassert(&mut self) {
        for index in 0..self.fans.len() {
            if self.interrupted() {
                return;
            }
            let outcome = match self.desired[index] {
                Desired::Untouched => continue,
                Desired::Releasing => {
                    self.release_fan(index);
                    continue;
                }
                Desired::Manual(rpm) => {
                    if fan::read_mode(&self.smc, &self.fans[index]) == FanMode::Manual {
                        continue;
                    }
                    self.info(format!(
                        "system reclaimed {} — re-engaging manual control…",
                        self.fans[index].name
                    ));
                    self.engage_manual(index)
                        .and_then(|()| self.write_tg(index, rpm))
                }
                Desired::Auto => {
                    if fan::read_mode(&self.smc, &self.fans[index]) != FanMode::Manual {
                        continue;
                    }
                    fan_to_auto(&self.smc, &self.fans[index])
                        .map_err(|e| werr(&e, "disable manual mode"))
                }
            };
            match outcome {
                Ok(()) => {
                    let _ = self.notes.send(Note::Applied);
                }
                Err(WErr::Interrupted) => return,
                Err(WErr::Msg(text)) => {
                    let _ = self.notes.send(Note::Error {
                        index: Some(index),
                        text,
                    });
                }
            }
        }
        self.maybe_release_ftst();
    }

    fn report_restore_error(&self, text: String) {
        if self.interrupted() {
            // On shutdown the receiver may already be going away.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "macfan: {text}");
        } else {
            let _ = self.notes.send(Note::Error { index: None, text });
        }
    }

    fn release_fan(&mut self, index: usize) {
        let fan = &self.fans[index];
        match fan_to_auto(&self.smc, fan) {
            Ok(()) => self.desired[index] = Desired::Untouched,
            Err(e) => {
                // Retry on the next reassertion without ever restoring the old target.
                self.desired[index] = Desired::Releasing;
                self.report_restore_error(format!("could not restore {}: {e}", fan.name));
            }
        }
    }

    fn restore_all(&mut self) {
        for index in 0..self.fans.len() {
            if self.desired[index] != Desired::Untouched {
                self.release_fan(index);
            }
        }
        self.maybe_release_ftst();
    }
}

fn retry_write(
    smc: &Smc,
    key: &str,
    data: &[u8],
    attempts: u32,
    abort: impl Fn() -> bool,
) -> Result<(), SmcError> {
    let mut last = SmcError::BadData;
    for _ in 0..attempts {
        if abort() {
            return Err(SmcError::Interrupted);
        }
        match smc.write(key, data) {
            Ok(()) => return Ok(()),
            Err(SmcError::NotPrivileged) => return Err(SmcError::NotPrivileged),
            Err(e) => last = e,
        }
        thread::sleep(WRITE_RETRY_DELAY);
    }
    Err(last)
}

fn fan_to_auto(smc: &Smc, fan: &Fan) -> Result<(), SmcError> {
    fan::write_mode(smc, fan, false)?;
    let tg = fan::tg_key(fan);
    if let Ok(data) = fan::encode_rpm(smc, &tg, 0.0) {
        let _ = retry_write(smc, &tg, &data, TG_RETRIES, || false);
    }
    Ok(())
}

fn werr(e: &SmcError, action: &str) -> WErr {
    match e {
        SmcError::Interrupted => WErr::Interrupted,
        SmcError::NotPrivileged => WErr::Msg(SUDO_MSG.into()),
        SmcError::SmcResult(0x82) => WErr::Msg(format!(
            "could not {action}: rejected by thermal manager (SMC 0x82)"
        )),
        SmcError::SmcResult(0x86) => WErr::Msg(format!("could not {action}: key is not writable")),
        e => WErr::Msg(format!("could not {action}: {e}")),
    }
}

pub fn force_auto(smc: &Smc, fans: &[Fan]) -> Vec<String> {
    let mut problems = Vec::new();
    for fan in fans {
        if let Err(e) = fan_to_auto(smc, fan) {
            let text = match werr(&e, "set auto mode") {
                WErr::Msg(m) => m,
                WErr::Interrupted => continue,
            };
            problems.push(format!("{}: {text}", fan.name));
        }
    }
    if problems.is_empty()
        && smc.exists("Ftst")
        && smc.read("Ftst").ok().and_then(|v| v.as_u32()) == Some(1)
        && let Err(e) = smc.write("Ftst", &[0])
    {
        problems.push(format!(
            "could not release thermal-manager unlock (Ftst): {e}"
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn fan(index: u32) -> Fan {
        Fan {
            index,
            name: format!("Fan {index}"),
            min: 1000.0,
            max: 5000.0,
            actual: 0.0,
            target: 0.0,
            mode: FanMode::Auto,
            md_key: Some(format!("F{index}md")),
        }
    }

    #[test]
    fn release_interrupts_unlock_discards_stale_targets_and_allows_resume() {
        let (tx, writes) = mpsc::channel();
        let locked = Cell::new(true);
        let smc = Smc::mock_fans(move |key, data| {
            if let Some(bytes) = data {
                if key == "F0md" && bytes == [1] && locked.replace(false) {
                    return Err(SmcError::SmcResult(0x82));
                }
                tx.send((key.to_string(), bytes.to_vec())).unwrap();
            }
            Ok(0)
        });
        let controller = Controller::with_smc(vec![fan(0)], smc);
        let target = |rpm| Cmd::SetTarget { index: 0, rpm };
        let next = || writes.recv_timeout(Duration::from_secs(2)).unwrap();

        controller.send(target(2333.0));
        assert_eq!(next(), ("Ftst".into(), vec![1]));
        controller.send(target(2500.0));
        controller.release();
        // The 3 s unlock delay must be interrupted. Neither pending RPM may land.
        assert_eq!(next(), ("Ftst".into(), vec![0]));
        controller.send(target(3500.0));
        assert_eq!(next(), ("F0md".into(), vec![1]));
        assert_eq!(next(), ("F0Tg".into(), 3500f32.to_le_bytes().to_vec()));
        controller.release();
        assert_eq!(next(), ("F0md".into(), vec![0]));
        assert_eq!(next(), ("F0Tg".into(), vec![0; 4]));
        drop(controller);
        assert!(
            writes.try_recv().is_err(),
            "exit must leave released fans alone"
        );
    }

    #[test]
    fn release_covers_partial_writes_but_leaves_external_manual_fans_alone() {
        let (tx, modes) = mpsc::channel();
        let smc = Smc::mock_fans(move |key, data| {
            if let Some(bytes) = data {
                if key.ends_with("Tg") && bytes != [0; 4] {
                    return Err(SmcError::NotPrivileged);
                }
                if key.ends_with("md") {
                    tx.send((key.to_string(), bytes[0])).unwrap();
                }
            }
            // Fan 1 was already in manual mode when this controller started.
            Ok(u8::from(key == "F1md"))
        });
        let controller = Controller::with_smc(vec![fan(0), fan(1)], smc);
        controller.release();
        for index in 0..2 {
            controller.send(Cmd::SetTarget { index, rpm: 2000.0 });
            assert!(matches!(
                controller.rx.recv_timeout(Duration::from_secs(2)),
                Ok(Note::Error { .. })
            ));
        }
        controller.release();
        drop(controller);
        assert_eq!(
            modes.iter().collect::<Vec<_>>(),
            vec![("F0md".into(), 1), ("F0md".into(), 0)]
        );
    }
}
