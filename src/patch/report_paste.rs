//! Holds bracketed pastes until a complete CVB report can be excluded.
use std::time::{Duration, Instant};
use super::paste::{PASTE_END, PASTE_START};
const MAX_HELD: usize = 16 * 1024 * 1024;
const STALL: Duration = Duration::from_secs(30);
#[derive(Debug, Default)]
pub(crate) struct ReportPasteGuard { held: Vec<u8>, in_paste: bool, passthrough: bool, deadline: Option<Instant> }
impl ReportPasteGuard {
 pub(crate) fn new() -> Self { Self::default() }
 pub(crate) fn poll_timeout_ms(&self, now: Instant) -> Option<u16> { let left=self.deadline?.saturating_duration_since(now); let ms=left.as_millis()+u128::from(left.subsec_nanos()%1_000_000!=0); Some(ms.max(1).min(u128::from(u16::MAX)) as u16) }
 pub(crate) fn feed(&mut self, bytes:&[u8], now:Instant)->Vec<u8>{ let mut out=Vec::new(); for &b in bytes { self.held.push(b); self.process(&mut out); } self.deadline=if self.held.is_empty(){None}else{Some(now+STALL)}; out }
 pub(crate) fn flush_if_due(&mut self, now:Instant)->Vec<u8>{ if !self.deadline.is_some_and(|d|now>=d){return Vec::new()} self.deadline=None; if self.in_paste && crate::clipboard::report_prefix_matches(self.held.strip_prefix(PASTE_START).unwrap_or(&self.held)){self.held.clear();self.in_paste=false;self.passthrough=false;return Vec::new()} let out=std::mem::take(&mut self.held); if self.in_paste {self.passthrough=true;} out }
 fn process(&mut self,out:&mut Vec<u8>){
  if self.passthrough { if self.held.ends_with(PASTE_END){out.extend_from_slice(&self.held);self.held.clear();self.passthrough=false;self.in_paste=false;} else if self.held.len()>PASTE_END.len(){let split=self.held.len()-(PASTE_END.len()-1);out.extend_from_slice(&self.held[..split]);self.held.drain(..split);} return; }
  if !self.in_paste { if let Some(at)=find(&self.held,PASTE_START){out.extend_from_slice(&self.held[..at]);self.held.drain(..at);self.in_paste=true;} else {let keep=partial_suffix(&self.held,PASTE_START);let split=self.held.len()-keep;out.extend_from_slice(&self.held[..split]);self.held.drain(..split);return;} }
  if let Some(at)=find(&self.held[PASTE_START.len().min(self.held.len())..],PASTE_END){let start=PASTE_START.len();let end=start+at;let body=self.held[start..end].to_vec();if !crate::clipboard::intercept_report_paste(&body){out.extend_from_slice(&self.held[..end+PASTE_END.len()]);}else{out.extend_from_slice(b"\r\nCVB: Own report detected. Restoring previous command block.\r\n");}self.held.drain(..end+PASTE_END.len());self.in_paste=false;self.process(out);return;}
  if self.held.len()>MAX_HELD {if crate::clipboard::report_prefix_matches(self.held.strip_prefix(PASTE_START).unwrap_or(&self.held)){self.held.clear();self.in_paste=false;}else{self.passthrough=true;self.process(out);}}
 }
}
fn find(h:&[u8],n:&[u8])->Option<usize>{h.windows(n.len()).position(|w|w==n)}
fn partial_suffix(b:&[u8],m:&[u8])->usize{(1..m.len()).rev().find(|&n|b.ends_with(&m[..n])).unwrap_or(0)}
#[cfg(test)] mod tests { use super::*; #[test] fn fragmented_marker_and_ordinary_text(){let mut g=ReportPasteGuard::new();let n=Instant::now();assert_eq!(g.feed(b"echo hi\x1b[20",n),b"echo hi");assert!(g.feed(b"0~hello",n).is_empty());assert_eq!(g.feed(b"\x1b[201~next",n),b"\x1b[200~hello\x1b[201~next");} #[test] fn unrelated_paste_forwarded(){let mut g=ReportPasteGuard::new();let n=Instant::now();let p=b"\x1b[200~echo ordinary\n\x1b[201~";assert_eq!(g.feed(p,n),p);} #[test] fn timeout_releases_unrelated_partial_paste(){let mut g=ReportPasteGuard::new();let n=Instant::now();assert!(g.feed(b"\x1b[200~ordinary",n).is_empty());assert_eq!(g.flush_if_due(n+STALL),b"\x1b[200~ordinary");} }
