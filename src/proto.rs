//! Protocolo entre el guardián de una sesión y sus clientes (gestor, `nido attach`).
//!
//! Trama: `u32` big-endian con la longitud de lo que sigue, un `u8` con el tipo y la carga.
//! Los mensajes de control van en JSON; los de terminal, en bytes tal cual.

use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Ninguna trama legítima se acerca: el historial se recorta muy por debajo.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Escribe, y el último que escribe o cambia de tamaño fija el tamaño del PTY.
    Driver,
    /// Solo mira: nunca cambia el tamaño (la vista de texto, el móvil leyendo).
    Viewer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub role: Role,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    /// `None` si el proceso murió por una señal.
    pub code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRequest {
    /// Todo el historial, o solo desde la última vez que el programa lo mandó borrar.
    pub all: bool,
    /// Solo la pantalla actual (sin historial): menús, permisos, el modo de Claude…
    #[serde(default)]
    pub screen: bool,
    /// Solo lo de este arranque (desde la marca de rearranque) y la pantalla, hasta tantos
    /// bytes (ver `Emu::launch_text`). Un guardián de antes no lo conoce: lo ignora y contesta
    /// según `all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<usize>,
    /// Con `screen`: delante de la pantalla, dónde está el cursor (ver [`with_cursor`]). Un
    /// guardián de antes no lo conoce: da la pantalla sola.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cursor: bool,
}

/// Lo que va delante de la pantalla cuando se pide con `cursor`: no puede salir en ella (la
/// pantalla no lleva NUL).
const CURSOR_MARK: &str = "\0cursor ";

/// La pantalla con el cursor delante (fila y columna, desde 1): `\0cursor <fila> <columna>\n`.
pub fn with_cursor(screen: &str, (row, col): (u16, u16)) -> String {
    format!("{CURSOR_MARK}{row} {col}\n{screen}")
}

/// El cursor (si lo trae: un guardián de antes no) y la pantalla de lo que contesta el guardián
/// a una petición con `cursor`.
pub fn split_cursor(text: &str) -> (Option<(u16, u16)>, &str) {
    let Some(rest) = text.strip_prefix(CURSOR_MARK) else {
        return (None, text);
    };
    let Some((pos, screen)) = rest.split_once('\n') else {
        return (None, text);
    };
    let mut n = pos.split(' ').map(|x| x.parse::<u16>().ok());
    match (n.next().flatten(), n.next().flatten(), n.next()) {
        (Some(r), Some(c), None) => (Some((r, c)), screen),
        _ => (None, text),
    }
}

impl HistoryRequest {
    /// Lo de este arranque, hasta `cap` bytes. Con `all`: un guardián de antes da todo el
    /// historial, que también lo lleva (cuesta más, pero no falta nada).
    pub fn launch(cap: usize) -> Self {
        Self {
            all: true,
            screen: false,
            launch: Some(cap),
            cursor: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello(Hello),
    Input(Vec<u8>),
    Resize(Size),
    Output(Vec<u8>),
    Snapshot(Vec<u8>),
    Exit(ExitInfo),
    HistoryRequest(HistoryRequest),
    History(Vec<u8>),
    /// Que el guardián pare la sesión (en Windows, donde no hay SIGTERM).
    Stop,
}

impl Frame {
    fn kind(&self) -> u8 {
        match self {
            Frame::Hello(_) => 1,
            Frame::Input(_) => 2,
            Frame::Resize(_) => 3,
            Frame::Output(_) => 4,
            Frame::Snapshot(_) => 5,
            Frame::Exit(_) => 6,
            Frame::HistoryRequest(_) => 7,
            Frame::History(_) => 8,
            Frame::Stop => 9,
        }
    }

    fn payload(&self) -> Vec<u8> {
        let json =
            |r: serde_json::Result<Vec<u8>>| r.expect("los mensajes de control se serializan");
        match self {
            Frame::Hello(v) => json(serde_json::to_vec(v)),
            Frame::Resize(v) => json(serde_json::to_vec(v)),
            Frame::Exit(v) => json(serde_json::to_vec(v)),
            Frame::HistoryRequest(v) => json(serde_json::to_vec(v)),
            Frame::Input(b) | Frame::Output(b) | Frame::Snapshot(b) | Frame::History(b) => {
                b.clone()
            }
            Frame::Stop => Vec::new(),
        }
    }

    fn decode(kind: u8, payload: Vec<u8>) -> io::Result<Frame> {
        fn json<T: for<'de> Deserialize<'de>>(p: &[u8]) -> io::Result<T> {
            serde_json::from_slice(p).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Ok(match kind {
            1 => Frame::Hello(json(&payload)?),
            2 => Frame::Input(payload),
            3 => Frame::Resize(json(&payload)?),
            4 => Frame::Output(payload),
            5 => Frame::Snapshot(payload),
            6 => Frame::Exit(json(&payload)?),
            7 => Frame::HistoryRequest(json(&payload)?),
            8 => Frame::History(payload),
            9 => Frame::Stop,
            k => {
                let msg = format!("tipo de trama desconocido: {k}");
                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
            }
        })
    }
}

/// La trama entera, lista para escribir.
pub fn encode(frame: &Frame) -> io::Result<Vec<u8>> {
    let payload = frame.payload();
    let len = u32::try_from(payload.len() + 1)
        .ok()
        .filter(|&l| l as usize <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "trama demasiado grande"))?;
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.push(frame.kind());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &Frame) -> io::Result<()> {
    let buf = encode(frame)?;
    w.write_all(&buf).await?;
    w.flush().await
}

/// `None` si el otro lado cerró limpiamente entre tramas.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        let msg = format!("longitud de trama no válida: {len}");
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let payload = buf.split_off(1);
    Frame::decode(buf[0], payload).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_every_kind() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let frames = vec![
            Frame::Hello(Hello {
                role: Role::Viewer,
                cols: 80,
                rows: 24,
            }),
            Frame::Input(b"ls\r".to_vec()),
            Frame::Resize(Size {
                cols: 120,
                rows: 40,
            }),
            Frame::Output(vec![0x1b, b'[', b'm', 0, 255]),
            Frame::Snapshot(b"\x1b[2J".to_vec()),
            Frame::Exit(ExitInfo { code: Some(3) }),
            Frame::Exit(ExitInfo { code: None }),
            Frame::HistoryRequest(HistoryRequest {
                all: true,
                screen: false,
                launch: None,
                cursor: false,
            }),
            Frame::HistoryRequest(HistoryRequest {
                all: false,
                screen: true,
                launch: None,
                cursor: true,
            }),
            Frame::HistoryRequest(HistoryRequest::launch(1024)),
            Frame::History(Vec::new()),
            Frame::Stop,
        ];
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        for f in &frames {
            write_frame(&mut a, f).await.unwrap();
        }
        drop(a);
        for f in &frames {
            assert_eq!(read_frame(&mut b).await.unwrap().as_ref(), Some(f));
        }
        assert_eq!(read_frame(&mut b).await.unwrap(), None);
    }

    #[test]
    fn history_requests_old_and_new() {
        // Sin `launch`, como siempre (un guardián de antes la entiende igual).
        let old = HistoryRequest {
            all: false,
            screen: true,
            launch: None,
            cursor: false,
        };
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"all":false,"screen":true}"#
        );
        // Un guardián de antes no sabe de `launch`: lo ignora y da todo el historial (`all`).
        #[derive(serde::Deserialize)]
        struct Before {
            all: bool,
            #[serde(default)]
            screen: bool,
        }
        let new = HistoryRequest::launch(256 * 1024);
        let b: Before = serde_json::from_slice(&serde_json::to_vec(&new).unwrap()).unwrap();
        assert!(b.all && !b.screen);
        assert_eq!(new.launch, Some(256 * 1024));
        // Y uno de ahora entiende las de antes.
        let r: HistoryRequest = serde_json::from_str(r#"{"all":true}"#).unwrap();
        assert_eq!(r.launch, None);
        assert!(!r.cursor);
    }

    #[test]
    fn the_cursor_goes_in_front_of_the_screen() {
        let t = with_cursor("fila 1\nfila 2", (2, 5));
        assert_eq!(split_cursor(&t), (Some((2, 5)), "fila 1\nfila 2"));
        // Un guardián de antes da la pantalla sola.
        assert_eq!(split_cursor("fila 1"), (None, "fila 1"));
        assert_eq!(split_cursor(""), (None, ""));
        // Algo raro: tal cual, sin cursor.
        for odd in [
            "\0cursor 1\nx",
            "\0cursor a b\nx",
            "\0cursor 1 2 3\nx",
            "\0cursor 1 2",
        ] {
            assert_eq!(split_cursor(odd), (None, odd), "{odd:?}");
        }
    }

    #[tokio::test]
    async fn rejects_oversized_and_unknown_frames() {
        let _limit = crate::watchdog::limit(std::time::Duration::from_secs(60));
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&(u32::MAX).to_be_bytes()).await.unwrap();
        assert!(read_frame(&mut b).await.is_err());

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 1, 99]).await.unwrap();
        assert!(read_frame(&mut b).await.is_err());

        let (mut a, _b) = tokio::io::duplex(64);
        let big = Frame::Output(vec![0; MAX_FRAME + 1]);
        assert!(write_frame(&mut a, &big).await.is_err());
    }
}
