// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Heitor Faria

//! `bigbox-shell` — Tauri IPC commands: config CRUD + the embedded service
//! WebView host, plus the GTK overlay layout that positions those webviews.
//! This is one of the two Tauri-edge crates; it is a sibling of
//! `bigbox-vorcaro` (neither depends on the other — they join only at the app).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use tauri::menu::{CheckMenuItemBuilder, Menu, MenuItemBuilder, PredefinedMenuItem};
use tauri::{AppHandle, Emitter, Manager, State, WebviewBuilder, WebviewUrl};
use tauri::{LogicalPosition, LogicalSize};

use bigbox_config::config::{self, AppConfig, UserService};
use bigbox_config::services::{self, ServiceDef};
use bigbox_core::layout::{SIDEBAR_W, TITLEBAR_H};
use bigbox_kdeconnect::{Contact, KdeConnectHandle, PairedDevice};

// ── Shared state ─────────────────────────────────────────────────

#[derive(Default)]
pub struct AppState {
    /// Labels of all service WebViews that have been created
    pub created_views: Mutex<HashSet<String>>,
    /// Label of the currently visible service WebView (if any)
    pub active_view:   Mutex<Option<String>>,
    /// Unread badge counts keyed by WebView label (e.g. "svc-discord")
    pub badges:        Mutex<HashMap<String, u32>>,
    /// Last-seen inbox unread count for email services, parsed from the page
    /// title. Separate from `badges` so navigation away from the inbox (which
    /// drops the title count) doesn't reset the new-mail baseline.
    pub mail_counts:   Mutex<HashMap<String, u32>>,
    /// Per-service zoom level (1.0 = 100%). Persists for the session.
    pub zoom_levels:   Mutex<HashMap<String, f64>>,
    /// Last moment each service WebView was visible (see `hibernate`).
    pub last_used:     Mutex<HashMap<String, std::time::Instant>>,
    /// Labels whose web process was terminated by the hibernation sweep.
    pub hibernated:    Mutex<HashSet<String>>,
    /// Pending `(label, uptime secs)` web-process spawns (see `memguard`).
    pub spawn_marks:   Mutex<Vec<(String, f64)>>,
    /// Web process PID attributed to each service label (see `memguard`).
    pub web_pids:      Mutex<HashMap<String, u32>>,
    /// Last memguard recycle of each service label.
    pub recycled_at:   Mutex<HashMap<String, std::time::Instant>>,
    /// Unattributed over-limit PIDs already logged by memguard.
    pub reported_pids: Mutex<HashSet<u32>>,
    /// When the main window lost focus; `None` while focused (see `memguard`).
    pub window_blurred_at: Mutex<Option<std::time::Instant>>,
}

// ── Config commands ──────────────────────────────────────────────

#[tauri::command]
pub fn get_config() -> AppConfig {
    config::load()
}

#[tauri::command]
pub fn get_catalog() -> Vec<ServiceDef> {
    services::load_catalog()
}

#[tauri::command]
pub fn add_service(
    service_type: String,
    display_name: String,
    url:          Option<String>,
) -> AppConfig {
    let mut cfg = config::load();

    let count = cfg.services.iter()
        .filter(|s| s.service_type == service_type)
        .count();

    let id = if count == 0 {
        service_type.clone()
    } else {
        format!("{service_type}_{}", count + 1)
    };

    // Only keep a non-empty http(s) override; otherwise fall back to catalog URL.
    let url = url.and_then(|u| {
        let u = u.trim().to_string();
        (u.starts_with("http://") || u.starts_with("https://")).then_some(u)
    });

    cfg.services.push(UserService {
        id, service_type, display_name, url, enabled: true, hibernate: false,
    });
    config::save(&cfg);
    cfg
}

#[tauri::command]
pub fn remove_service(
    app:   AppHandle,
    state: State<'_, AppState>,
    id:    String,
) -> AppConfig {
    let label = svc_label(&id);

    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.close();
    }

    state.created_views.lock().unwrap().remove(&label);
    state.hibernated.lock().unwrap().remove(&label);
    state.last_used.lock().unwrap().remove(&label);

    let mut active = state.active_view.lock().unwrap();
    if active.as_deref() == Some(&label) {
        *active = None;
    }
    drop(active);

    let mut cfg = config::load();
    cfg.services.retain(|s| s.id != id);
    config::save(&cfg);
    cfg
}

#[tauri::command]
pub fn reorder_services(ids: Vec<String>) -> AppConfig {
    let mut cfg = config::load();

    let mut ordered: Vec<UserService> = ids.iter()
        .filter_map(|id| cfg.services.iter().find(|s| &s.id == id).cloned())
        .collect();

    for svc in &cfg.services {
        if !ordered.iter().any(|s| s.id == svc.id) {
            ordered.push(svc.clone());
        }
    }

    cfg.services = ordered;
    config::save(&cfg);
    cfg
}


/// JS injected into every service WebView.
/// Watches document.title for "(N)" / "[N]" prefix and calls update_badge.
const BADGE_MONITOR_SCRIPT: &str = r#"
(function(){
  const label = '__BADGE_LABEL__';
  function parse(t){
    // Count may sit at the start ("(3) WhatsApp") or mid-title
    // ("Inbox (23,068) - you@gmail.com - Gmail"), and may carry thousands
    // separators, so match anywhere and keep only the digits.
    var m = t.match(/\(([\d.,\s]+)\)/) || t.match(/\[([\d.,\s]+)\]/) || t.match(/^(\d+) /);
    if(!m) return 0;
    var digits = m[1].replace(/[^\d]/g, '');
    return digits ? parseInt(digits, 10) : 0;
  }
  // Report only when the parsed count changes — NOT on every title change.
  // Gmail rewrites its title constantly; reporting each one floods the host
  // with IPC and destabilizes the webview into reload loops.
  var last = -1;
  function check(){
    var c = parse(document.title);
    if(c === last) return;
    last = c;
    var payload = {label: label, count: c, title: document.title};
    try{
      window.__TAURI__.core.invoke('update_badge', payload);
    }catch(_){
      try{
        window.__TAURI_INTERNALS__.invoke('update_badge', payload);
      }catch(__){ }
    }
  }
  new MutationObserver(check)
    .observe(document.documentElement, {subtree:true, childList:true, characterData:true});
  setInterval(check, 3000);
  check();
})();
"#;

/// Keep the page's WebAudio context suspended while nothing is actually
/// playing. WhatsApp/Telegram Web prime an AudioContext at load and never let
/// it go idle, so WebKitGTK's GStreamer pulsesink holds an *uncorked* PipeWire
/// playback stream open forever. KDE's task manager treats any uncorked stream
/// from the window's PID as "playing audio" and overlays a speaker indicator on
/// the taskbar button — which sits on top of the notification-count badge.
///
/// We auto-suspend each AudioContext shortly after creation and after playback
/// ends, and resume it the instant real playback starts (a media element plays,
/// or an AudioScheduledSourceNode / Audio() is started). Suspended contexts let
/// WebKit cork/close the PipeWire stream, so the speaker indicator disappears
/// while notification sounds still play on demand.
const AUDIO_IDLE_SCRIPT: &str = r#"
(function(){
  var IDLE_MS = 1500;
  var ctxs = new Set();
  function anyPlaying(){
    var els = document.querySelectorAll('audio,video');
    for(var i=0;i<els.length;i++){
      var e = els[i];
      if(!e.paused && !e.ended && e.currentTime > 0 && e.readyState > 2) return true;
    }
    return false;
  }
  function maybeSuspend(ctx){
    if(ctx.__bbActive) return;
    if(anyPlaying()) return;
    if(ctx.state === 'running'){ try{ ctx.suspend(); }catch(_){} }
  }
  function scheduleIdle(ctx){
    clearTimeout(ctx.__bbTimer);
    ctx.__bbTimer = setTimeout(function(){ maybeSuspend(ctx); }, IDLE_MS);
  }
  function resume(ctx){
    if(ctx.state === 'suspended'){ try{ ctx.resume(); }catch(_){} }
  }
  function wrap(Orig){
    if(!Orig) return Orig;
    function Wrapped(){
      var ctx = new Orig(arguments[0]);
      ctxs.add(ctx);
      // Resume + (re)arm idle timer whenever a source node starts.
      var oc = ctx.createBufferSource;
      if(oc){ ctx.createBufferSource = function(){
        var n = oc.apply(ctx, arguments);
        var os = n.start;
        n.start = function(){ ctx.__bbActive = true; resume(ctx); var r = os.apply(n, arguments);
          n.addEventListener('ended', function(){ ctx.__bbActive = false; scheduleIdle(ctx); });
          return r; };
        return n;
      }; }
      scheduleIdle(ctx);
      return ctx;
    }
    Wrapped.prototype = Orig.prototype;
    return Wrapped;
  }
  try{ window.AudioContext = wrap(window.AudioContext); }catch(_){}
  try{ window.webkitAudioContext = wrap(window.webkitAudioContext); }catch(_){}

  // Media elements: resume any suspended ctx on play; re-arm idle on pause/end.
  function onPlay(){ ctxs.forEach(resume); }
  function onStop(){ ctxs.forEach(scheduleIdle); }
  document.addEventListener('play', onPlay, true);
  document.addEventListener('playing', onPlay, true);
  document.addEventListener('pause', onStop, true);
  document.addEventListener('ended', onStop, true);
})();
"#;

/// Override Notification.permission so WebKitGTK reports "granted" on page load.
/// WebKitGTK does not persist Notification API permission across sessions.
const NOTIFICATION_GRANT_SCRIPT: &str = r#"
(function(){
  if(typeof Notification !== 'undefined'){
    Object.defineProperty(Notification, 'permission', {
      get: function(){ return 'granted'; },
      configurable: true
    });
    var origReq = Notification.requestPermission;
    Notification.requestPermission = function(cb){
      if(cb) cb('granted');
      return Promise.resolve('granted');
    };
  }
})();
"#;

/// Carbonio new-mail driver. Carbonio's title carries no unread count and it
/// fires its notification from a service worker (which WebKitGTK gives the host
/// no way to intercept), so we poll the Inbox unread count ourselves and drive
/// the sidebar badge (via `update_badge`) plus a toast on an increase.
///
/// Source of truth is Carbonio's own SOAP API — `GetFolderRequest` for folder
/// id 2 (Inbox), authenticated by the session cookie. If that ever fails we fall
/// back to scraping the folder tree ("Inbox14"). We poll every few seconds and
/// only toast on a rise — reading mail (count drops) never notifies.
const CARBONIO_DRIVER: &str = r#"
(function(){
  const label='__BADGE_LABEL__';
  function invoke(c,a){ try{return window.__TAURI__.core.invoke(c,a);}
    catch(_){ try{return window.__TAURI_INTERNALS__.invoke(c,a);}catch(__){} } }

  // Preferred source: Carbonio's own SOAP API (folder id 2 = Inbox). Uses the
  // session cookie (credentials:'include'); a read, so no CSRF needed. Returns
  // the Inbox unread count, or null if the API isn't usable here.
  function apiUnread(){
    return fetch('/service/soap/GetFolderRequest', {
      method:'POST', credentials:'include',
      headers:{'Content-Type':'application/json'},
      body: JSON.stringify({ Header:{context:{_jsns:'urn:zimbra'}},
        Body:{ GetFolderRequest:{ _jsns:'urn:zimbraMail', folder:{ l:'2' } } } })
    }).then(function(r){ return r.json(); }).then(function(j){
      var f = j && j.Body && j.Body.GetFolderResponse && j.Body.GetFolderResponse.folder;
      if(Array.isArray(f)) f=f[0];
      return (f && typeof f.u==='number') ? f.u : (f ? (parseInt(f.u,10)||0) : null);
    });
  }

  // Fallback: scrape the folder tree ("Inbox14" / "Inbox999+"). Less robust.
  function domUnread(){
    var items=document.querySelectorAll('[data-testid^="accordion-folder-item"]');
    var total=0, found=false;
    for(var i=0;i<items.length;i++){
      var full=(items[i].textContent||'').trim();
      if(full.indexOf('Inbox')!==0) continue;
      found=true;
      var m=full.slice(5).match(/^([\d.,]+)/);
      total+=(m ? (parseInt(m[1].replace(/[^\d]/g,''),10)||0) : 0);
    }
    return found ? total : null;
  }

  var lastTotal=-1, useApi=true;
  function report(total){
    if(total==null || total===lastTotal) return;
    if(lastTotal>=0 && total>lastTotal){
      var d=total-lastTotal;
      invoke('notify_mail',{summary:'Carbonio', body:(d===1?'1 new email':(d+' new emails'))});
    }
    lastTotal=total;
    invoke('update_badge',{label:label, count:total, title:''});
  }
  function check(){
    if(useApi){
      apiUnread().then(function(u){
        if(u==null){ useApi=false; report(domUnread()); }   // API unusable → DOM fallback
        else report(u);
      }).catch(function(){ useApi=false; report(domUnread()); });
    } else {
      report(domUnread());
    }
  }
  setInterval(check, 5000);
  setTimeout(check, 2500);
})();
"#;

/// Outlook new-mail driver. Outlook's title carries no count and it has no
/// cookie-auth API we can call (it reads unread from token-auth Graph), so we
/// read the Inbox unread from the folder list: the Inbox `role="treeitem"`
/// renders its name + count + "unread" ("Caixa de Entrada88não lidas"). We take
/// the count before that unread word, drive the badge, and toast on a rise.
const OUTLOOK_DRIVER: &str = r#"
(function(){
  const label='__BADGE_LABEL__';
  function invoke(c,a){ try{return window.__TAURI__.core.invoke(c,a);}
    catch(_){ try{return window.__TAURI_INTERNALS__.invoke(c,a);}catch(__){} } }
  function unread(){
    var ti=document.querySelectorAll('[role="treeitem"]');
    if(!ti.length) return null;                          // folder list not present
    for(var i=0;i<ti.length;i++){
      // "<count> unread" / "<count> não lidas" (".o lidas" dodges the ã encoding)
      var m=(ti[i].textContent||'').match(/(\d[\d.,]*)\s*(?:unread|n.o lidas)/i);
      if(m) return parseInt(m[1].replace(/[^\d]/g,''),10)||0;
    }
    return 0;                                            // list visible, none unread
  }
  var last=-1;
  function check(){
    var u=unread();
    if(u==null || u===last) return;
    if(last>=0 && u>last){
      var d=u-last;
      invoke('notify_mail',{summary:'Outlook', body:(d===1?'1 new email':(d+' new emails'))});
    }
    last=u;
    invoke('update_badge',{label:label, count:u, title:''});
  }
  setInterval(check, 5000);
  setTimeout(check, 3000);
})();
"#;

// WebKitGTK doesn't synthesize image File entries on the DOM `paste` event
// from GTK clipboard image targets — WhatsApp/Telegram see e.clipboardData
// with no items and silently drop the paste. We listen for paste events;
// when no image is present, we read the async Clipboard API (enabled via
// javascript_can_access_clipboard), wrap any image blob as a File, and
// re-dispatch a synthetic paste with a populated DataTransfer.
const CLIPBOARD_IMAGE_SHIM: &str = r#"
(function(){
  var REENTRY = '__bigbox_paste_reentry__';
  document.addEventListener('paste', function(ev){
    if(ev[REENTRY]) return;
    var cd = ev.clipboardData;
    if(cd){
      if(cd.files && cd.files.length) return;
      if(cd.items){
        for(var i=0;i<cd.items.length;i++){
          if(cd.items[i].type && cd.items[i].type.indexOf('image/') === 0) return;
        }
      }
    }
    if(!navigator.clipboard || !navigator.clipboard.read) return;
    var target = ev.target;
    navigator.clipboard.read().then(function(items){
      var jobs = [];
      items.forEach(function(item){
        item.types.forEach(function(t){
          if(t.indexOf('image/') === 0){
            jobs.push(item.getType(t).then(function(blob){
              return new File([blob], 'pasted-image.' + (t.split('/')[1]||'png'), {type: t});
            }));
          }
        });
      });
      if(!jobs.length) return;
      Promise.all(jobs).then(function(files){
        if(!files.length) return;
        var dt = new DataTransfer();
        files.forEach(function(f){ dt.items.add(f); });
        var synth = new ClipboardEvent('paste', {
          bubbles: true,
          cancelable: true,
          clipboardData: dt
        });
        synth[REENTRY] = true;
        (target || document.activeElement || document.body).dispatchEvent(synth);
      });
    }).catch(function(){});
  }, true);
})();
"#;


// WhatsApp Web detects MSE codec support via MediaSource.isTypeSupported and,
// when the engine reports HE-AAC capability, ships videos as HE-AAC v2 + PS
// inside fragmented MP4. WebKitGTK 4.1's GStreamer pipeline (avdec_aac /
// fdkaacdec / faad) all mishandle that codec_data and either silence audio
// or abort the whole video pipeline. By rejecting the HE-AAC family in
// isTypeSupported we force WhatsApp to fall back to plain AAC-LC
// (mp4a.40.2), which the default decoder handles correctly.
const CODEC_FILTER_SCRIPT: &str = r#"
(function(){
  if(typeof MediaSource === 'undefined') return;
  var BLOCKED = /mp4a\.40\.(5|29|39)/i;
  function patch(obj){
    if(!obj || !obj.isTypeSupported) return;
    var orig = obj.isTypeSupported.bind(obj);
    obj.isTypeSupported = function(type){
      if(typeof type === 'string' && BLOCKED.test(type)) return false;
      return orig(type);
    };
  }
  patch(window.MediaSource);
  if(typeof window.ManagedMediaSource !== 'undefined'){
    patch(window.ManagedMediaSource);
  }
})();
"#;

// WebKitGTK 4.1 has a bug in the `<video src=blob:...>` (non-MSE) path: the
// video stream decodes but audio is silently dropped — confirmed against an
// AAC-LC fmp4 sample where both http:// and MSE+SourceBuffer routes work
// fine. WhatsApp Web sometimes serves clips that way (service worker hands
// the page a Blob, the page does `video.src = URL.createObjectURL(blob)`),
// which is why audio drops there even after the HE-AAC filter.
//
// Workaround: when a same-origin blob: URL is assigned to a <video>, swap
// it for a synthetic MediaSource fed with the blob's bytes. That routes
// playback through `WebKitMediaSourceGStreamer` which handles audio
// correctly. We track blobs created via URL.createObjectURL so we can map
// the blob: URL back to its underlying Blob.
const BLOB_VIDEO_PATCH: &str = r#"
(function(){
  if(typeof MediaSource === 'undefined') return;

  function log(line){
    if(!window.__BB_DEBUG_CODEC) return;
    try {
      if(window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke){
        window.__TAURI__.core.invoke('bb_log', { line: '[' + new Date().toISOString() + '] ' + line });
      }
    } catch(_){}
  }

  // Probe the actual avc1 profile/level/compat from the avcC box so we can
  // hand addSourceBuffer the matching codec string. WebKit MSE rejects
  // mismatched profile claims even when the family is supported.
  function probeAvc(buf){
    var v = new Uint8Array(buf);
    var limit = Math.min(v.length - 8, 65536);
    for(var i = 0; i < limit; i++){
      if(v[i] === 0x61 && v[i+1] === 0x76 && v[i+2] === 0x63 && v[i+3] === 0x43){
        var profile = v[i+5];
        var profileCompat = v[i+6];
        var level = v[i+7];
        function hex(n){ return (n < 16 ? '0' : '') + n.toString(16); }
        return 'avc1.' + hex(profile) + hex(profileCompat) + hex(level);
      }
    }
    return null;
  }

  // Track which video elements we've already redirected so re-assignments
  // of the same blob don't loop. WeakMap key=video, value=string of last
  // redirected blob URL.
  var redirected = new WeakMap();
  // URLs that came from URL.createObjectURL(MediaSource) — never redirect those,
  // they're already MSE-backed and trying to fetch them fails ("Load failed").
  var skipUrls = new Set();
  var origCreate = URL.createObjectURL.bind(URL);
  URL.createObjectURL = function(obj){
    var url = origCreate(obj);
    if(obj instanceof MediaSource || (typeof ManagedMediaSource !== 'undefined' && obj instanceof ManagedMediaSource)){
      skipUrls.add(url);
    }
    return url;
  };
  var origRevoke = URL.revokeObjectURL.bind(URL);
  URL.revokeObjectURL = function(url){ skipUrls.delete(url); return origRevoke(url); };

  // URLs we've tried to fetch and failed — don't retry, prevents log spam
  // and CPU thrash from the polling loop hitting MSE-internal currentSrc
  // URLs that aren't fetchable.
  var failedUrls = new Set();

  function feedFromUrl(video, blobUrl){
    if(redirected.get(video) === blobUrl) return;
    if(failedUrls.has(blobUrl)) return;
    redirected.set(video, blobUrl);
    log('blob-patch: feedFromUrl ' + blobUrl);

    fetch(blobUrl).then(function(r){ return r.arrayBuffer(); }).then(function(buf){
      var avc = probeAvc(buf) || 'avc1.42E01E';
      var codec = 'video/mp4; codecs="' + avc + ',mp4a.40.2"';
      log('blob-patch: fetched bytes=' + buf.byteLength + ' avc=' + avc);

      // Stash the largest blob seen so devtools can extract it via
      // `await window.bbLastVideoB64()` for offline ffprobe inspection.
      if(buf.byteLength > 1000000){
        window.bbLastVideo = buf;
        window.bbLastVideoB64 = function(){
          var u8 = new Uint8Array(buf);
          var s = '';
          for(var i = 0; i < u8.length; i++) s += String.fromCharCode(u8[i]);
          return btoa(s);
        };
      }

      var ms = new MediaSource();
      var msUrl = origCreate(ms);
      // Mark our synthetic MediaSource URL so the poll/setter intercepts
      // ignore it — origCreate bypasses the URL.createObjectURL wrapper
      // that would normally add it to skipUrls.
      skipUrls.add(msUrl);
      // Use the underlying setter to skip our own intercept loop.
      origSetSrc.call(video, msUrl);

      var tag = 'sz=' + buf.byteLength;
      ms.addEventListener('sourceended', function(){ log('blob-patch: sourceended ' + tag); });
      ms.addEventListener('sourceclose', function(){ log('blob-patch: sourceclose ' + tag); });
      video.addEventListener('error', function(){
        var err = video.error;
        log('blob-patch: video error code=' + (err ? err.code : '?') + ' msg=' + (err ? err.message : '') + ' ' + tag);
      });
      video.addEventListener('stalled', function(){ log('blob-patch: video stalled ' + tag); });
      video.addEventListener('canplay', function(){ log('blob-patch: video canplay ' + tag); });
      video.addEventListener('playing', function(){ log('blob-patch: video PLAYING ' + tag); });

      ms.addEventListener('sourceopen', function once(){
        ms.removeEventListener('sourceopen', once);
        log('blob-patch: sourceopen ' + tag);
        var sb;
        try { sb = ms.addSourceBuffer(codec); }
        catch(e){
          log('blob-patch: addSourceBuffer FAIL codec=' + codec + ' err=' + e.message);
          try { sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E,mp4a.40.2"'); }
          catch(e2){ log('blob-patch: fallback addSourceBuffer FAIL ' + e2.message); return; }
        }
        sb.addEventListener('error', function(){ log('blob-patch: sb error ' + tag); });
        sb.addEventListener('abort', function(){ log('blob-patch: sb abort ' + tag); });

        // Chunked appendBuffer: WebKit MSE rejects/aborts a single huge
        // append (~11 MB observed). 1 MB chunks process reliably and let
        // the demuxer emit progress events between calls.
        var CHUNK = 1024 * 1024;
        var off = 0;
        var total = buf.byteLength;
        function appendNext(){
          if(off >= total){
            var br = (sb.buffered && sb.buffered.length)
              ? sb.buffered.start(0) + '-' + sb.buffered.end(0) : 'empty';
            log('blob-patch: append complete buffered=' + br + ' ' + tag);
            try { ms.endOfStream(); log('blob-patch: endOfStream OK ' + tag); }
            catch(e){ log('blob-patch: endOfStream FAIL ' + e.message + ' ' + tag); }
            return;
          }
          var end = Math.min(off + CHUNK, total);
          var slice = buf.slice(off, end);
          off = end;
          try { sb.appendBuffer(slice); }
          catch(e){ log('blob-patch: appendBuffer FAIL off=' + off + ' ' + e.message + ' ' + tag); }
        }
        sb.addEventListener('updateend', appendNext);
        appendNext();
      });
    }).catch(function(e){
      log('blob-patch: fetch FAIL ' + blobUrl + ' err=' + e.message);
      failedUrls.add(blobUrl);
      redirected.delete(video);
    });
  }

  // Capture the native <video>.src setter before anyone else can.
  var proto = HTMLMediaElement.prototype;
  var desc = Object.getOwnPropertyDescriptor(proto, 'src');
  if(!desc || !desc.set){ log('blob-patch: cannot capture src setter'); return; }
  var origSetSrc = desc.set;
  var origGetSrc = desc.get;

  function shouldIntercept(value){
    if(typeof value !== 'string' || !value.startsWith('blob:')) return false;
    // Skip MediaSource-backed blob URLs — already on the working pipeline.
    if(skipUrls.has(value)) return false;
    // Same-origin only — cross-origin blobs can't be fetched.
    return value.indexOf(location.origin) >= 0 || value.startsWith('blob:null/');
  }

  Object.defineProperty(proto, 'src', {
    configurable: true,
    enumerable: desc.enumerable,
    get: origGetSrc ? function(){ return origGetSrc.call(this); } : undefined,
    set: function(v){
      if(shouldIntercept(v) && (this.tagName === 'VIDEO')){
        feedFromUrl(this, v);
        return;
      }
      origSetSrc.call(this, v);
    }
  });

  // setAttribute('src', ...) bypasses the prototype setter — patch too.
  var origSetAttr = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function(name, value){
    if(this.tagName === 'VIDEO' && typeof name === 'string' && name.toLowerCase() === 'src'
       && shouldIntercept(value)){
      feedFromUrl(this, value);
      return;
    }
    return origSetAttr.call(this, name, value);
  };

  // Service-worker-served blob: URLs (e.g. WhatsApp) never pass through the
  // page's URL.createObjectURL nor through the property setters above —
  // the URL arrives already attached to a <video> via React's reconciler.
  // To catch those: poll every <video> in the DOM and, whenever a blob:
  // URL is on currentSrc/src that we haven't redirected yet, take over.
  function scanVideos(){
    var vids = document.querySelectorAll('video');
    for(var i = 0; i < vids.length; i++){
      var v = vids[i];
      // Use .src (the explicitly-set value), not .currentSrc — currentSrc
      // can reflect a MSE-internal URL that we can't fetch and don't need
      // to redirect.
      var s = v.src || '';
      if(shouldIntercept(s) && redirected.get(v) !== s && !failedUrls.has(s)){
        log('blob-patch: poll detected ' + s);
        feedFromUrl(v, s);
      }
    }
  }
  setInterval(scanVideos, 250);
  // Also rescan on any DOM mutation so we catch newly-added videos quickly.
  if(document.body){
    new MutationObserver(scanVideos).observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['src'] });
  } else {
    document.addEventListener('DOMContentLoaded', function(){
      new MutationObserver(scanVideos).observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['src'] });
    });
  }
})();
"#;


// Diagnostic-only: dumps every codec capability query, every MSE source-buffer
// addition/error, and every <video> error to /tmp/bigbox-codec-probe.log via
// the bb_log Tauri command. Used to chase down WhatsApp regressions when no
// DevTools is available. Safe to leave installed but produces a lot of log
// output for media-heavy sites.
const CODEC_PROBE_SCRIPT: &str = r#"
(function(){
  function log(line){
    if(!window.__BB_DEBUG_CODEC) return;
    try {
      if(window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke){
        window.__TAURI__.core.invoke('bb_log', { line: '[' + new Date().toISOString() + '] ' + line });
      }
    } catch(_){}
  }
  log('probe-init url=' + location.href);

  // Capture every URL.createObjectURL(blob) so we can see what mime type
  // WhatsApp/etc tag video blobs with — needed to decide BLOB_VIDEO_PATCH filter.
  if(typeof URL !== 'undefined' && URL.createObjectURL){
    var origCreate = URL.createObjectURL.bind(URL);
    URL.createObjectURL = function(obj){
      var url = origCreate(obj);
      try {
        if(obj instanceof Blob){
          log('createObjectURL blob type="' + (obj.type || '') + '" size=' + obj.size + ' url=' + url);
        } else if(obj && obj.constructor){
          log('createObjectURL object kind=' + obj.constructor.name + ' url=' + url);
        }
      } catch(_){}
      return url;
    };
  }

  if(typeof MediaSource !== 'undefined'){
    var origIs = MediaSource.isTypeSupported.bind(MediaSource);
    MediaSource.isTypeSupported = function(t){
      var r = origIs(t);
      log('isTypeSupported(' + t + ')=' + r);
      return r;
    };
    var origAdd = MediaSource.prototype.addSourceBuffer;
    MediaSource.prototype.addSourceBuffer = function(t){
      log('addSourceBuffer(' + t + ')');
      try { var sb = origAdd.call(this, t); log('addSourceBuffer OK ' + t); return sb; }
      catch(e){ log('addSourceBuffer FAIL ' + t + ' :: ' + e.message); throw e; }
    };
  }

  function watchVideo(v){
    if(v.__bbWatched) return;
    v.__bbWatched = true;
    v.addEventListener('error', function(){
      var e = v.error || {};
      log('video error code=' + e.code + ' msg=' + e.message + ' src=' + (v.currentSrc || v.src));
    });
    v.addEventListener('loadedmetadata', function(){
      log('video loadedmetadata duration=' + v.duration + ' src=' + (v.currentSrc || v.src));
    });
    v.addEventListener('stalled', function(){
      log('video stalled src=' + (v.currentSrc || v.src));
    });
    v.addEventListener('canplay', function(){ log('video canplay'); });
    v.addEventListener('playing', function(){ log('video playing'); });
  }
  // Watch all existing + future videos
  document.querySelectorAll('video').forEach(watchVideo);
  var mo = new MutationObserver(function(muts){
    muts.forEach(function(m){
      m.addedNodes && m.addedNodes.forEach(function(n){
        if(n.nodeType === 1){
          if(n.tagName === 'VIDEO') watchVideo(n);
          n.querySelectorAll && n.querySelectorAll('video').forEach(watchVideo);
        }
      });
    });
  });
  if(document.body){ mo.observe(document.body, { childList: true, subtree: true }); }
  else { document.addEventListener('DOMContentLoaded', function(){ mo.observe(document.body, { childList: true, subtree: true }); }); }
})();
"#;


// Captures Ctrl++ / Ctrl+- / Ctrl+0 keyboard shortcuts and Ctrl+wheel
// in the service WebView and forwards them to the `zoom_service` Tauri
// command. The native side mutates WebKit's zoom_level and remembers the
// value per-service. We intercept early (capture phase) so the page
// itself can't swallow the events, and call preventDefault so the
// browser's own zoom-on-wheel doesn't double-apply.
const ZOOM_SHORTCUT_SCRIPT: &str = r#"
(function(){
  function invoke(delta){
    try{
      window.__TAURI__.core.invoke('zoom_service', {delta: delta});
    }catch(_){
      try{
        window.__TAURI_INTERNALS__.invoke('zoom_service', {delta: delta});
      }catch(__){ }
    }
  }
  document.addEventListener('keydown', function(ev){
    if(!(ev.ctrlKey || ev.metaKey)) return;
    var k = ev.key;
    if(k === '+' || k === '=' || k === 'Add'){
      ev.preventDefault(); ev.stopPropagation(); invoke(0.1);
    } else if(k === '-' || k === '_' || k === 'Subtract'){
      ev.preventDefault(); ev.stopPropagation(); invoke(-0.1);
    } else if(k === '0'){
      ev.preventDefault(); ev.stopPropagation(); invoke(0.0);
    }
  }, true);
  document.addEventListener('wheel', function(ev){
    if(!(ev.ctrlKey || ev.metaKey)) return;
    ev.preventDefault(); ev.stopPropagation();
    invoke(ev.deltaY < 0 ? 0.1 : -0.1);
  }, {capture: true, passive: false});
})();
"#;

// ── WebView commands ─────────────────────────────────────────────

/// Open (or show) the embedded WebView for a service.
/// On Linux, collapses shell to 64px sidebar so service fills remaining width.
/// MUST be sync (not async) — GTK calls require the main thread.
#[tauri::command]
/// Apply correct position+size to a service WebView on Linux.
/// Position the overlaid service webview over the content area (right of the
/// sidebar, below the titlebar) so it doesn't block shell input. Linux/other
/// only: on Windows each service is its own borderless WebviewWindow placed at
/// the window level (see `position_service_window`), so this is a no-op there.
pub fn apply_svc_bounds(app: &AppHandle, wv: &tauri::Webview<tauri::Wry>) {
    #[cfg(not(target_os = "windows"))]
    {
        let Some(win) = app.get_window("main") else { return };
        let scale = win.scale_factor().unwrap_or(1.0);
        let phys  = win.inner_size().unwrap_or_default();
        let lw = phys.width  as f64 / scale;
        let lh = phys.height as f64 / scale;
        let x  = SIDEBAR_W as f64;
        let y  = TITLEBAR_H as f64;
        let _  = wv.set_bounds(tauri::Rect {
            position: tauri::Position::Logical(tauri::LogicalPosition::new(x, y)),
            size:     tauri::Size::Logical(tauri::LogicalSize::new(
                (lw - x).max(1.0),
                (lh - y).max(1.0),
            )),
        });
    }
    #[cfg(target_os = "windows")]
    let _ = (app, wv);
}

/// Windows: content-area placement (logical px) for a service window — right of
/// the sidebar, below the titlebar — derived from the main window's size.
#[cfg(target_os = "windows")]
fn content_area(app: &AppHandle) -> (f64, f64, f64, f64) {
    let x = SIDEBAR_W as f64;
    let y = TITLEBAR_H as f64;
    if let Some(window) = app.get_window("main") {
        let scale = window.scale_factor().unwrap_or(1.0);
        let phys  = window.inner_size().unwrap_or_default();
        let lw = phys.width  as f64 / scale;
        let lh = phys.height as f64 / scale;
        (x, y, (lw - x).max(1.0), (lh - y).max(1.0))
    } else {
        (x, y, 800.0, 600.0)
    }
}

/// Windows: build one hidden, borderless, content-area-sized service
/// `WebviewWindow` owned by the main window. WebView2 controllers only paint
/// when their webview is created on the UI thread at startup, so this is called
/// from precreate_service_windows in setup(); open_service then reveals/raises.
#[cfg(target_os = "windows")]
fn build_service_window_win(
    app: &AppHandle,
    service_id: &str,
    label: &str,
    url: &str,
    user_agent: Option<&str>,
) -> Result<(), String> {
    if app.get_webview_window(label).is_some() {
        return Ok(());
    }
    let parsed: tauri::Url = url.parse().map_err(|e| format!("{e}"))?;
    let session_dir = services::session_dir(service_id);
    std::fs::create_dir_all(&session_dir).ok();
    let (x, y, cw, ch) = content_area(app);
    let badge = BADGE_MONITOR_SCRIPT.replace("__BADGE_LABEL__", label);
    // Created hidden (visible(false)) at the content area. Created-hidden is
    // what lets a later show() from a command handler actually reveal it (a
    // window hidden after creation via the event loop won't re-show from a
    // command); occlusion is disabled (see run()) so it paints once shown.
    let wb = tauri::WebviewWindowBuilder::new(app, label.to_string(), WebviewUrl::External(parsed))
        .data_directory(session_dir)
        .initialization_script(badge)
        .initialization_script(ZOOM_SHORTCUT_SCRIPT)
        .initialization_script(AUDIO_IDLE_SCRIPT)
        .decorations(false)
        .skip_taskbar(true)
        .shadow(false)
        .visible(false)
        .inner_size(cw, ch)
        .position(x, y);
    // Own it to the main window (stays above it, closes with it). parent()
    // consumes the builder, so handle the error path explicitly.
    let mut wb = match app.get_webview_window("main") {
        Some(mw) => wb.parent(&mw).map_err(|e| e.to_string())?,
        None => wb,
    };
    if is_whatsapp_service(service_id) {
        wb = wb.initialization_script(bigbox_driver_assets::whatsapp());
    } else if is_telegram_service(service_id) {
        wb = wb.initialization_script(bigbox_driver_assets::telegram());
    }
    if let Some(ua) = user_agent {
        wb = wb.user_agent(ua);
    }
    wb.build().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn open_service(
    app:        AppHandle,
    state:      State<'_, AppState>,
    service_id: String,
    url:        String,
    user_agent: Option<String>,
) -> Result<(), String> {
    let label  = svc_label(&service_id);

    // The view losing the active slot was in use until now.
    if let Some(prev) = state.active_view.lock().unwrap().clone() {
        crate::hibernate::mark_used(&state, &prev);
    }

    // Collapse shell to sidebar-only (Linux GtkBox packing)
    #[cfg(target_os = "linux")]
    collapse_shell_impl(&app);

    // Linux/other: hide the other in-window service webviews. (Windows raises
    // the active window instead — see below.)
    #[cfg(not(target_os = "windows"))]
    {
        let created = state.created_views.lock().unwrap();
        for lbl in created.iter() {
            if let Some(wv) = app.get_webview(lbl) {
                let _ = wv.hide();
                if *lbl != label {
                    crate::hibernate::set_gpu_compositing(&wv, false);
                }
            }
        }
    }

    ensure_service_webview_created(
        &app,
        &state,
        &service_id,
        &label,
        &url,
        user_agent.as_deref(),
    )?;
    crate::hibernate::wake_if_hibernated(&app, &state, &label);
    crate::hibernate::mark_used(&state, &label);

    // Linux/other: show the in-window webview and bound it to the content area.
    #[cfg(not(target_os = "windows"))]
    if let Some(wv) = app.get_webview(&label) {
        crate::hibernate::set_gpu_compositing(&wv, true);
        wv.show().map_err(|e| e.to_string())?;
        apply_svc_bounds(&app, &wv);
    }

    #[cfg(target_os = "windows")]
    let prev_active = state.active_view.lock().unwrap().clone();

    *state.active_view.lock().unwrap() = Some(label.clone());

    // Windows: hide the previously-active service window (it has already
    // rendered, so it re-shows fine later) and show()+set_focus() the selected
    // one. show()/hide() are the only window ops that take effect from a command
    // handler, and hiding the previous window is what reliably reveals the new
    // one (set_focus alone doesn't reorder sibling owned windows).
    #[cfg(target_os = "windows")]
    {
        if let Some(prev) = prev_active {
            if prev != label {
                if let Some(pw) = app.get_webview_window(&prev) {
                    let _ = pw.hide();
                }
            }
        }
        if let Some(ww) = app.get_webview_window(&label) {
            let _ = ww.show();
            let _ = ww.set_focus();
        }
        // Showing the window isn't enough: the inner webview stays hidden
        // (SetIsVisible(false) from creation), so the rendered content doesn't
        // composite. Show the webview itself too.
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.show();
        }
    }

    Ok(())
}

/// Pre-create a service WebView in background to speed up first open.
#[tauri::command]
pub fn preload_service(
    app:        AppHandle,
    state:      State<'_, AppState>,
    service_id: String,
    url:        String,
    user_agent: Option<String>,
) -> Result<(), String> {
    let label = svc_label(&service_id);

    ensure_service_webview_created(
        &app,
        &state,
        &service_id,
        &label,
        &url,
        user_agent.as_deref(),
    )?;

    let is_active = state.active_view.lock().unwrap().as_deref() == Some(label.as_str());
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.hide();
        if !is_active {
            crate::hibernate::set_gpu_compositing(&wv, false);
        }
        apply_svc_bounds(&app, &wv);
    }

    Ok(())
}


/// True for OAuth / sign-in URLs that must stay inside the embedded webview so
/// they share the service's cookie jar. If these are sent to the system browser
/// (xdg-open) the login completes in a *different* cookie store and the embedded
/// view never becomes authenticated. Everything else (links inside a message,
/// etc.) should still open externally.
#[cfg(target_os = "linux")]
fn is_login_url(url: &str) -> bool {
    // Host-based allowlist of identity providers used by the bundled services.
    const AUTH_HOSTS: &[&str] = &[
        "accounts.google.com",
        "accounts.youtube.com",
        "login.microsoftonline.com",
        "login.live.com",
        "login.microsoft.com",
        "login.windows.net",
        "account.live.com",
        "oauth.telegram.org",
        "github.com/login",
        "slack.com/oauth",
        "discord.com/oauth",
        "discord.com/login",
    ];
    let lower = url.to_ascii_lowercase();
    AUTH_HOSTS.iter().any(|h| {
        // match scheme-agnostic host or host+path prefix
        lower.contains(&format!("://{h}")) || lower.contains(&format!("://www.{h}"))
    })
}

/// Auto-grant notification/media permissions for service WebViews,
/// enable clipboard + HTML5 media settings, and route external links
/// (target="_blank" / window.open) to the system browser via xdg-open —
/// except OAuth/login URLs, which stay in the embedded view (see is_login_url).
#[cfg(target_os = "linux")]
fn setup_webview_permissions(wv: &tauri::Webview) {
    let _ = wv.with_webview(|platform_wv| {
        use webkit2gtk::{
            NavigationPolicyDecision, NavigationPolicyDecisionExt, PermissionRequest,
            PermissionRequestExt, PolicyDecisionExt, PolicyDecisionType, SettingsExt,
            URIRequestExt, WebViewExt,
        };
        let inner = platform_wv.inner();

        // 1. Auto-grant all permission prompts (notifications, mic, camera, clipboard…)
        inner.connect_permission_request(|_wv, request: &PermissionRequest| {
            request.allow();
            true
        });

        // 2. Tune WebKit settings so WhatsApp/Telegram behave like a desktop browser:
        //    - JS clipboard access  → image paste in chat
        //    - HTML5 media + MediaSource + hardware accel → video playback
        if let Some(settings) = inner.settings() {
            settings.set_javascript_can_access_clipboard(true);
            settings.set_javascript_can_open_windows_automatically(true);
            settings.set_enable_media(true);
            settings.set_enable_mediasource(true);
            settings.set_enable_media_capabilities(true);
            settings.set_enable_media_stream(true);
            settings.set_enable_encrypted_media(true);
            settings.set_enable_webaudio(true);
            settings.set_enable_webgl(true);
            settings.set_enable_html5_database(true);
            settings.set_enable_html5_local_storage(true);
            settings.set_enable_smooth_scrolling(true);
            // NOTE: do not change hardware_acceleration_policy here — main.rs
            // disables DMABUF/compositing on NVIDIA to avoid WebKitGTK
            // rendering bugs; forcing Always would re-trigger them.
        }

        // 3. target="_blank" / window.open → OAuth/login URLs stay in the
        //    embedded view (so they share the cookie jar and login can
        //    complete); every other URL is handed to the system browser.
        inner.connect_decide_policy(|wv, decision, dtype| {
            use webkit2gtk::glib::Cast;
            if dtype != PolicyDecisionType::NewWindowAction {
                return false;
            }
            let Some(nav) = decision.dynamic_cast_ref::<NavigationPolicyDecision>() else {
                return false;
            };
            let Some(action) = nav.navigation_action() else {
                return false;
            };
            let url = action
                .request()
                .and_then(|r| r.uri())
                .map(|s| s.to_string())
                .unwrap_or_default();
            if is_login_url(&url) {
                wv.load_uri(&url);
            } else if url.starts_with("http://") || url.starts_with("https://") {
                let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
            }
            decision.ignore();
            true
        });

        // 4. window.open() that bypasses decide-policy (rare). Same rule:
        //    login URLs load in place, the rest go to the system browser.
        inner.connect_create(|wv, action| {
            let url = action
                .request()
                .and_then(|r| r.uri())
                .map(|s| s.to_string())
                .unwrap_or_default();
            if is_login_url(&url) {
                wv.load_uri(&url);
            } else if url.starts_with("http://") || url.starts_with("https://") {
                let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
            }
            None
        });

        // 5. Downloads. Telegram/WhatsApp deliver attachments via blob: URLs
        //    triggered by <a download> or window.open(blob:). decide_policy
        //    only handles http(s); blob: navigations fall through to
        //    WebContext::download-started, where we must pick a destination
        //    (default destination is empty → download fails silently).
        if let Some(ctx) = inner.context() {
            use webkit2gtk::{DownloadExt, WebContextExt};
            ctx.connect_download_started(|_ctx, download| {
                download.connect_decide_destination(|dl, suggested| {
                    let dir = dirs::download_dir()
                        .or_else(dirs::home_dir)
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    let _ = std::fs::create_dir_all(&dir);

                    let safe = suggested.rsplit('/').next().unwrap_or("download");
                    let safe = if safe.is_empty() { "download" } else { safe };

                    let mut target = dir.join(safe);
                    if target.exists() {
                        let stem = target.file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "download".into());
                        let ext = target.extension()
                            .map(|s| format!(".{}", s.to_string_lossy()))
                            .unwrap_or_default();
                        for n in 1..10_000 {
                            let candidate = dir.join(format!("{stem} ({n}){ext}"));
                            if !candidate.exists() { target = candidate; break; }
                        }
                    }

                    let uri = format!("file://{}", target.to_string_lossy());
                    dl.set_allow_overwrite(false);
                    dl.set_destination(&uri);
                    true
                });
            });
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn setup_webview_permissions(_wv: &tauri::Webview) {}

/// Windows: pre-create every configured service as a hidden, borderless,
/// content-area-sized WebviewWindow at boot. WebView2 controllers only
/// initialize and paint when their webview is created on the UI thread at
/// startup; a webview created later from a command leaves the controller 0x0
/// (gray/black). open_service then just shows/raises the matching window.
#[cfg(target_os = "windows")]
pub fn precreate_service_windows(app: &AppHandle) {
    let cfg = config::load();
    let catalog = services::load_catalog();
    let state: State<'_, AppState> = app.state();
    for us in cfg.services.iter().filter(|s| s.enabled) {
        // Vorcaro's local panel is created separately; skip it here.
        if is_vorcaro_panel(&us.id) { continue; }
        let Some(def) = catalog.iter().find(|d| d.id == us.service_type) else { continue };
        let label = svc_label(&us.id);
        if build_service_window_win(app, &us.id, &label, &def.url, def.user_agent.as_deref()).is_ok() {
            state.created_views.lock().unwrap().insert(label);
        }
    }
    // No boot park needed: every window is created hidden, so the shell's
    // welcome screen shows until the user opens a service.
}

/// Windows: size/position every service window onto the main window's content
/// area. Only effective on the event-loop thread, so it's called from the
/// Moved/Resized handler (set_position/set_size apply there) to keep the
/// borderless service windows pinned to the content area as the main window
/// moves and resizes. Visibility is handled separately by place_service_windows.
#[cfg(target_os = "windows")]
pub fn reposition_service_windows(app: &AppHandle) {
    let Some(main) = app.get_webview_window("main") else { return };
    let scale  = main.scale_factor().unwrap_or(1.0);
    let origin = main.outer_position().unwrap_or_default();
    let size   = main.inner_size().unwrap_or_default();
    let off_x = (SIDEBAR_W as f64 * scale).round() as i32;
    let off_y = (TITLEBAR_H as f64 * scale).round() as i32;
    let w = (size.width  as i32 - off_x).max(1) as u32;
    let h = (size.height as i32 - off_y).max(1) as u32;
    let pos = tauri::PhysicalPosition::new(origin.x + off_x, origin.y + off_y);
    let sz  = tauri::PhysicalSize::new(w, h);
    let state: State<'_, AppState> = app.state();
    let labels: Vec<String> = state.created_views.lock().unwrap().iter().cloned().collect();
    for lbl in labels {
        if let Some(ww) = app.get_webview_window(&lbl) {
            let _ = ww.set_position(pos);
            let _ = ww.set_size(sz);
        }
    }
}

fn ensure_service_webview_created(
    app: &AppHandle,
    state: &State<'_, AppState>,
    service_id: &str,
    label: &str,
    url: &str,
    user_agent: Option<&str>,
) -> Result<(), String> {
    if state.created_views.lock().unwrap().contains(label) {
        return Ok(());
    }

    if app.get_webview(label).is_some() {
        state.created_views.lock().unwrap().insert(label.to_string());
        return Ok(());
    }

    let window = app.get_window("main").ok_or("main window missing")?;
    let session_dir = services::session_dir(service_id);
    std::fs::create_dir_all(&session_dir).ok();

    // Vorcaro's Studio is a local HTML panel — no external URL, no chat-service
    // injection scripts, no UA override. Treated like any other sidebar service
    // for sizing/visibility purposes but loaded from frontend/vorcaro/index.html.
    if is_vorcaro_panel(service_id) {
        return create_local_panel(app, state, &window, label, "vorcaro/index.html", session_dir);
    }

    // The SMS pane is another local HTML panel (frontend/sms/index.html), driven
    // by the native KDE Connect peer rather than a web URL.
    if is_sms_panel(service_id) {
        return create_local_panel(app, state, &window, label, "sms/index.html", session_dir);
    }

    // ── Windows: pre-created at boot; this is the rare runtime fallback ─────
    // (e.g. a service added without an app restart). Build the same kind of
    // hidden borderless window; it won't paint until the next launch (runtime-
    // created WebView2 controllers stay 0x0), but it's tracked and correct.
    #[cfg(target_os = "windows")]
    {
        build_service_window_win(app, service_id, label, url, user_agent)?;
        state.created_views.lock().unwrap().insert(label.to_string());
        return Ok(());
    }

    // ── Linux / other: overlaid child webview inside the main window ────────
    #[cfg(not(target_os = "windows"))]
    {
        let parsed_url: tauri::Url = url.parse().map_err(|e| format!("{e}"))?;
        let badge_script = BADGE_MONITOR_SCRIPT.replace("__BADGE_LABEL__", label);
        let mut builder = WebviewBuilder::new(label, WebviewUrl::External(parsed_url))
            .data_directory(session_dir)
            .initialization_script(&badge_script)
            .initialization_script(ZOOM_SHORTCUT_SCRIPT);

        // WebKitGTK-only shims (notification-permission persistence, GTK
        // clipboard image paste, HE-AAC decode, blob:<video> audio drop) — work
        // around WebKitGTK 4.1 bugs; dead weight / harmful elsewhere. Linux-only.
        #[cfg(target_os = "linux")]
        {
            builder = builder
                .initialization_script(NOTIFICATION_GRANT_SCRIPT)
                .initialization_script(CLIPBOARD_IMAGE_SHIM)
                .initialization_script(CODEC_FILTER_SCRIPT)
                .initialization_script(BLOB_VIDEO_PATCH)
                .initialization_script(AUDIO_IDLE_SCRIPT);
        }

        // Vorcaro driver — only for the chat services we can actually drive.
        if is_whatsapp_service(service_id) {
            builder = builder.initialization_script(bigbox_driver_assets::whatsapp());
        } else if is_telegram_service(service_id) {
            builder = builder.initialization_script(bigbox_driver_assets::telegram());
        }

        if std::env::var("BB_DEBUG_CODEC").is_ok() {
            builder = builder
                .initialization_script("window.__BB_DEBUG_CODEC = true;")
                .initialization_script(CODEC_PROBE_SCRIPT);
        }

        // Carbonio fires its new-mail notification from a service worker, which
        // WebKitGTK gives the host no way to intercept. So instead we scrape the
        // Inbox unread count from the folder tree and raise the toast ourselves.
        if service_id == "carbonio" || service_id.starts_with("carbonio_") {
            builder = builder
                .initialization_script(&CARBONIO_DRIVER.replace("__BADGE_LABEL__", label));
        }

        if service_id == "outlook" || service_id.starts_with("outlook_") {
            builder = builder
                .initialization_script(&OUTLOOK_DRIVER.replace("__BADGE_LABEL__", label));
        }

        // UA override is a WebKitGTK accommodation; WebView2 uses its native UA.
        #[cfg(target_os = "linux")]
        if let Some(ua) = user_agent {
            builder = builder.user_agent(ua);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = user_agent;

        let (init_pos, init_size) = {
            let scale = window.scale_factor().unwrap_or(1.0);
            let phys  = window.inner_size().unwrap_or_default();
            let lw = phys.width  as f64 / scale;
            let lh = phys.height as f64 / scale;
            let x  = SIDEBAR_W as f64;
            let y  = TITLEBAR_H as f64;
            (
                LogicalPosition::new(x, y),
                LogicalSize::new((lw - x).max(1.0), (lh - y).max(1.0)),
            )
        };
        match window.add_child(builder, init_pos, init_size) {
            Ok(wv) => {
                state.created_views.lock().unwrap().insert(label.to_string());
                crate::hibernate::mark_used(state, label);
                crate::memguard::note_spawn(state, label);
                crate::hibernate::apply_lean_cache_model(&wv);
                setup_webview_permissions(&wv);
                Ok(())
            }
            Err(e) => {
                if app.get_webview(label).is_some() {
                    state.created_views.lock().unwrap().insert(label.to_string());
                    Ok(())
                } else {
                    Err(e.to_string())
                }
            }
        }
    }
}

/// Hide the currently visible service WebView
#[tauri::command]
pub fn hide_service(
    app:   AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if let Some(label) = state.active_view.lock().unwrap().as_ref() {
        if let Some(wv) = app.get_webview(label) {
            wv.hide().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Reload a service WebView (refreshes the page content)
#[tauri::command]
pub fn reload_service(
    app:   AppHandle,
    _state: State<'_, AppState>,
    id:    String,
) -> Result<(), String> {
    let label = svc_label(&id);
    if let Some(wv) = app.get_webview(&label) {
        wv.eval("window.location.reload()").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Show a native GTK context menu for a service item.
/// On Linux/GTK, native menus always render above WebViews.
#[tauri::command]
pub fn show_service_menu(
    app:    AppHandle,
    _state: State<'_, AppState>,
    id:     String,
    x:      f64,
    y:      f64,
) -> Result<(), String> {
    let window = app.get_window("main").ok_or("main window missing")?;
    let mark_read = MenuItemBuilder::with_id(format!("mark-read-{id}"), "Mark all as read")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let reload = MenuItemBuilder::with_id(format!("reload-{id}"), "Reload")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let hibernate_on = config::load().services.iter().any(|s| s.id == id && s.hibernate);
    let hibernate = CheckMenuItemBuilder::with_id(format!("hibernate-{id}"), "Hibernate when idle")
        .checked(hibernate_on)
        .build(&app)
        .map_err(|e| e.to_string())?;
    let separator = PredefinedMenuItem::separator(&app).map_err(|e| e.to_string())?;
    let remove = MenuItemBuilder::with_id(format!("remove-{id}"), "Remove")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let menu = Menu::with_items(&app, &[&mark_read, &reload, &hibernate, &separator, &remove])
        .map_err(|e| e.to_string())?;

    window
        .popup_menu_at(&menu, LogicalPosition::new(x, y))
        .map_err(|e| e.to_string())
}

/// Mute/unmute all media in every open service WebView
#[tauri::command]
pub fn set_muted(
    app:   AppHandle,
    state: State<'_, AppState>,
    muted: bool,
) -> Result<(), String> {
    let script = if muted {
        // mute existing + observe future elements
        r#"(function(){
          document.querySelectorAll('video,audio').forEach(m=>m.muted=true);
          if(window.__bigboxMuteObs){window.__bigboxMuteObs.disconnect();}
          window.__bigboxMuteObs=new MutationObserver(function(ml){
            ml.forEach(function(m){m.addedNodes.forEach(function(n){
              if(n.nodeType===1){
                if(n.matches&&n.matches('video,audio'))n.muted=true;
                n.querySelectorAll&&n.querySelectorAll('video,audio').forEach(function(e){e.muted=true;});
              }
            });});
          });
          window.__bigboxMuteObs.observe(document.body||document.documentElement,{childList:true,subtree:true});
        })();"#
    } else {
        // unmute existing + stop observer
        r#"(function(){
          document.querySelectorAll('video,audio').forEach(m=>m.muted=false);
          if(window.__bigboxMuteObs){window.__bigboxMuteObs.disconnect();window.__bigboxMuteObs=null;}
        })();"#
    };

    let created = state.created_views.lock().unwrap();
    for label in created.iter() {
        if let Some(wv) = app.get_webview(label) {
            let _ = wv.eval(script);
        }
    }
    drop(created);

    let mut cfg = config::load();
    cfg.muted = muted;
    config::save(&cfg);
    Ok(())
}

/// Adjust zoom for the active service WebView.
/// `delta` semantics: > 0 zoom-in, < 0 zoom-out, 0.0 reset to 100%.
/// Returns the new zoom level as a percentage (e.g. 110 for 110%).
#[tauri::command]
#[allow(unused_variables)]
pub fn zoom_service(
    app:   AppHandle,
    state: State<'_, AppState>,
    delta: f64,
) -> Result<u32, String> {
    let label = state
        .active_view
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "no active service".to_string())?;

    let mut levels = state.zoom_levels.lock().unwrap();
    let current = *levels.get(&label).unwrap_or(&1.0);
    let next = if delta == 0.0 {
        1.0
    } else {
        (current + delta).clamp(0.5, 3.0)
    };
    levels.insert(label.clone(), next);
    drop(levels);

    #[cfg(target_os = "linux")]
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.with_webview(move |platform_wv| {
            use webkit2gtk::WebViewExt;
            platform_wv.inner().set_zoom_level(next);
        });
    }

    Ok((next * 100.0).round() as u32)
}

/// Expand shell to full width (for welcome screen / dialogs).
/// Call hide_service first if a service is visible.
#[tauri::command]
#[allow(unused_variables)]
pub fn expand_shell(app: AppHandle) {
    #[cfg(target_os = "linux")]
    expand_shell_impl(&app);
}

/// Collapse shell to 64px sidebar (when service is active).
#[tauri::command]
#[allow(unused_variables)]
pub fn collapse_shell(app: AppHandle) {
    #[cfg(target_os = "linux")]
    collapse_shell_impl(&app);
}




/// Called by service WebViews when document.title changes (badge monitoring script).
/// Stores the count and emits a "badge-update" event to the main shell.
#[tauri::command]
pub fn update_badge(
    app:   AppHandle,
    state: State<'_, AppState>,
    label: String,
    count: u32,
    title: Option<String>,
) -> Result<(), String> {
    {
        let mut badges = state.badges.lock().unwrap();
        badges.insert(label.clone(), count);
        let has_any = badges.values().any(|&v| v > 0);
        refresh_tray_icon(&app, has_any);
    }

    // New-mail detection for email services, driven off the raw page title
    // rather than the generic badge `count` (Gmail formats its count with
    // thousands separators — "Inbox (23,068)" — which the JS regex can't read,
    // and the count is the full unread total, not "new since last seen").
    //
    // We only act when the title actually exposes an inbox count; non-inbox
    // titles (a message subject, "Gmail", a different folder) parse to None and
    // leave the baseline untouched, so flipping between the inbox and a message
    // never looks like a flood of new mail.
    if let Some((display_name, _stype)) = email_service(&label) {
        if let Some(n) = title.as_deref().and_then(parse_mail_count) {
            let base = { state.mail_counts.lock().unwrap().insert(label.clone(), n) };
            if let Some(old) = base {
                if n > old {
                    let delta = n - old;
                    let body = if delta == 1 {
                        "1 new email".to_string()
                    } else {
                        format!("{delta} new emails")
                    };
                    notify_new_mail(&display_name, &body);
                }
            }
        }
    }

    app.emit("badge-update", serde_json::json!({ "label": label, "count": count }))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Raise a native new-mail toast on behalf of a scraping driver (Carbonio),
/// which detects new mail from the DOM rather than the browser notification API.
#[tauri::command]
pub fn notify_mail(summary: String, body: String) {
    let summary = if summary.trim().is_empty() { "New mail".to_string() } else { summary };
    notify_new_mail(&summary, &body);
}

// ── SMS (native KDE Connect peer) ────────────────────────────────
// The pane drives these over IPC; replies arrive as Tauri events
// (sms-conversations / sms-thread / sms-received / sms-device / sms-pairing-
// request) emitted by the engine event-forwarding loop in the app crate.

/// Phones BigBox has discovered and/or paired with.
#[tauri::command]
pub fn sms_devices(kc: State<'_, KdeConnectHandle>) -> Vec<PairedDevice> {
    kc.devices()
}

/// Phone contacts (name/numbers/photo) for resolving SMS numbers to names.
#[tauri::command]
pub fn sms_contacts(kc: State<'_, KdeConnectHandle>) -> Vec<Contact> {
    kc.contacts()
}

/// Ask the active device for its conversation list.
#[tauri::command]
pub fn sms_list_conversations(kc: State<'_, KdeConnectHandle>) -> bool {
    kc.list_conversations()
}

/// Ask the active device for the full history of one thread.
#[tauri::command]
pub fn sms_load_thread(kc: State<'_, KdeConnectHandle>, thread_id: i64) -> bool {
    kc.load_thread(thread_id)
}

/// Send an SMS to one or more addresses via the active device.
#[tauri::command]
pub fn sms_send(kc: State<'_, KdeConnectHandle>, addresses: Vec<String>, body: String) -> bool {
    kc.send_sms(addresses, body)
}

/// Begin pairing with a discovered device (accept on the phone).
#[tauri::command]
pub fn sms_request_pair(kc: State<'_, KdeConnectHandle>, device_id: String) -> bool {
    kc.request_pair(&device_id)
}

/// Accept a pairing request the phone initiated.
#[tauri::command]
pub fn sms_accept_pair(kc: State<'_, KdeConnectHandle>, device_id: String) -> bool {
    kc.accept_pair(&device_id)
}

/// Forget a paired device.
#[tauri::command]
pub fn sms_unpair(kc: State<'_, KdeConnectHandle>, device_id: String) -> bool {
    kc.unpair(&device_id)
}

/// Raise a new-SMS desktop toast (reuses the new-mail notification path). The
/// badge count is driven separately by [`set_sms_badge`] from the engine's
/// real unread count.
pub fn raise_sms_notification(sender: &str, body: &str) {
    let summary = if sender.trim().is_empty() {
        "New SMS".to_string()
    } else {
        sender.to_string()
    };
    notify_new_mail(&summary, body);
}

/// Set the SMS sidebar/tray badge to the real unread-conversation count.
pub fn set_sms_badge(app: &AppHandle, count: u32) {
    let state: State<'_, AppState> = app.state();
    let label = svc_label("sms");
    {
        let mut badges = state.badges.lock().unwrap();
        badges.insert(label.clone(), count);
        let has_any = badges.values().any(|&v| v > 0);
        refresh_tray_icon(app, has_any);
    }
    let _ = app.emit("badge-update", serde_json::json!({ "label": label, "count": count }));
}

/// Boot the KDE Connect peer: build the engine, manage its handle for the IPC
/// commands, run discovery/links, and forward engine events to the SMS pane.
/// Called once from the app's `setup`. Safe to call even if no phone is present.
pub fn start_sms(app: AppHandle) {
    use bigbox_kdeconnect::{self as kc, Config, Event};

    let base = config::config_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let device_name = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "BigBox".to_string());
    // Only used to seed the cert on first run; later boots reuse the persisted id.
    let device_id = format!(
        "bigbox_{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    let cfg = Config { device_id, device_name, config_dir: base };
    let (handle, mut rx, engine) = match kc::new(cfg) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[bigbox] KDE Connect init failed: {e}");
            return;
        }
    };
    app.manage(handle);
    tauri::async_runtime::spawn(engine.run());

    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                Event::Conversations(list) => {
                    let _ = app2.emit("sms-conversations", list);
                }
                Event::Thread { thread_id, messages } => {
                    let _ = app2.emit(
                        "sms-thread",
                        serde_json::json!({ "threadId": thread_id, "messages": messages }),
                    );
                }
                Event::Incoming(msg) => {
                    let sender = msg
                        .addresses
                        .first()
                        .map(|a| a.display_name.clone().unwrap_or_else(|| a.address.clone()))
                        .unwrap_or_default();
                    raise_sms_notification(&sender, &msg.body);
                    let _ = app2.emit("sms-received", msg);
                }
                Event::Unread(count) => {
                    set_sms_badge(&app2, count);
                }
                Event::DeviceUpdated(dev) => {
                    let _ = app2.emit("sms-device", dev);
                }
                Event::PairingRequest { device_id, name } => {
                    let _ = app2.emit(
                        "sms-pairing-request",
                        serde_json::json!({ "deviceId": device_id, "name": name }),
                    );
                }
            }
        }
    });
}

/// Clear badge count for a specific service (called from context menu "Mark all as read")
#[tauri::command]
pub fn clear_badge(
    app:   AppHandle,
    state: State<'_, AppState>,
    label: String,
) -> Result<(), String> {
    {
        let mut badges = state.badges.lock().unwrap();
        badges.insert(label.clone(), 0);
        let has_any = badges.values().any(|&v| v > 0);
        refresh_tray_icon(&app, has_any);
    }
    app.emit("reset-badge", serde_json::json!({ "label": label }))
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn refresh_tray_icon(_app: &AppHandle, has_notifications: bool) {
    #[cfg(target_os = "linux")]
    {
        // KDE only honors the Unity LauncherEntry API for taskbar-button badges
        // (it ignores live _NET_WM_ICON changes for associated launchers). So we
        // emit that signal; KDE renders the count badge on the BigBox button.
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                let _ = rt.block_on(set_launcher_badge(has_notifications));
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = has_notifications;
}

/// Fire a desktop "new mail" toast for an email service. Off the IPC thread so
/// a slow notification daemon never stalls badge updates.
pub fn notify_new_mail(_title: &str, _body: &str) {
    #[cfg(target_os = "linux")]
    {
        let title = _title.to_string();
        let body = _body.to_string();
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                let _ = rt.block_on(send_desktop_notification(title, body));
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (_title, _body);
}

#[cfg(target_os = "linux")]
async fn send_desktop_notification(
    summary: String,
    body:    String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use zbus::Connection;
    use zbus::zvariant::Value;
    use std::collections::HashMap;

    let conn = Connection::session().await?;

    // org.freedesktop.Notifications.Notify — the cross-desktop toast API
    // (KDE's plasma-notify, GNOME, dunst, …). app_icon "bigbox" + the
    // desktop-entry hint let the daemon attribute the toast to our app.
    let actions: Vec<&str> = Vec::new();
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("desktop-entry", Value::new("bigbox"));

    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "BigBox",            // app_name
            0u32,                // replaces_id (0 = new toast)
            "bigbox",            // app_icon
            summary.as_str(),    // summary
            body.as_str(),       // body
            actions,             // actions
            hints,               // hints
            -1i32,               // expire_timeout (-1 = daemon default)
        ),
    ).await?;

    Ok(())
}

#[cfg(target_os = "linux")]
async fn set_launcher_badge(show: bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use zbus::Connection;
    use zbus::zvariant::{OwnedValue, Value};
    use std::collections::HashMap;

    let conn = Connection::session().await?;

    // KDE SmartLauncherBackend listens for this signal on any path/sender.
    // Must be emitted (not called) with signature sa{sv}.
    let mut props: HashMap<String, OwnedValue> = HashMap::new();
    props.insert("count-visible".into(), Value::new(show).try_into()?);
    props.insert("count".into(), Value::new(1i64).try_into()?);

    conn.emit_signal(
        None::<&str>,
        "/com/canonical/unity/launcherentry/1",
        "com.canonical.Unity.LauncherEntry",
        "Update",
        &("application://bigbox.desktop", props),
    ).await?;

    Ok(())
}


/// Open (or focus) the About window as a small standalone WebviewWindow.
#[tauri::command]
pub fn open_about(app: AppHandle) -> Result<(), String> {
    const LABEL: &str = "about";
    if let Some(win) = app.get_window(LABEL) {
        win.set_focus().map_err(|e| e.to_string())?;
        return Ok(());
    }
    tauri::WebviewWindowBuilder::new(
        &app,
        LABEL,
        tauri::WebviewUrl::App("about.html".into()),
    )
    .title("Sobre o BigBox")
    .inner_size(360.0, 420.0)
    .min_inner_size(300.0, 380.0)
    .max_inner_size(440.0, 500.0)
    .resizable(false)
    .decorations(false)
    .center()
    .build()
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Open a URL in the system default browser (xdg-open on Linux).
#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    // Security: only allow http/https URLs
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("Only http/https URLs are allowed".into());
    }

    std::process::Command::new("xdg-open")
        .arg(&url)
        .spawn()
        .map_err(|e| format!("Failed to open URL: {e}"))?;
    Ok(())
}

/// Diagnostic-only sink: lets injected JS append a line to a fixed log file
/// when the page can't expose console output. Used to capture the codec
/// detection sequence on services where DevTools isn't available.
#[tauri::command]
pub fn bb_log(line: String) {
    use std::io::Write;
    let path = "/tmp/bigbox-codec-probe.log";
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
    let _ = writeln!(f, "{line}");
}

// ── Helpers ──────────────────────────────────────────────────────

fn svc_label(service_id: &str) -> String {
    format!("svc-{service_id}")
}

/// Service types that are webmail clients, where a rising unread count means
/// "new mail arrived" and warrants a desktop notification.
fn is_email_service(service_type: &str) -> bool {
    matches!(service_type, "gmail" | "outlook" | "carbonio")
}

/// Resolve a WebView badge label (e.g. "svc-gmail") to its (display_name,
/// service_type) — or None if the label isn't a configured email service.
fn email_service(label: &str) -> Option<(String, String)> {
    let id = label.strip_prefix("svc-")?;
    let cfg = config::load();
    let svc = cfg.services.iter().find(|s| s.id == id)?;
    if !is_email_service(&svc.service_type) {
        return None;
    }
    Some((svc.display_name.clone(), svc.service_type.clone()))
}

/// Extract the inbox unread count from a webmail page title, or None if the
/// title doesn't expose one (a message subject, a non-inbox folder, etc.).
///
/// Matches a "(N)" group whose digits may carry thousands separators and which
/// is immediately followed by " - " / " – " — the "Inbox (23,068) - account"
/// layout webmail uses — so incidental parentheses in a subject line ("(GMT-3)",
/// "(user@host)") don't get mistaken for a count.
fn parse_mail_count(title: &str) -> Option<u32> {
    let mut search_from = 0;
    while let Some(open_rel) = title[search_from..].find('(') {
        let open = search_from + open_rel;
        let Some(close_rel) = title[open + 1..].find(')') else { break };
        let close = open + 1 + close_rel;
        let inside = &title[open + 1..close];
        let after = &title[close + 1..];

        let suffix_ok = after.starts_with(" - ") || after.starts_with(" – ");
        let only_count_chars = !inside.is_empty()
            && inside.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | ' '));
        if suffix_ok && only_count_chars {
            let digits: String = inside.chars().filter(char::is_ascii_digit).collect();
            if let Ok(n) = digits.parse::<u32>() {
                return Some(n);
            }
        }
        search_from = close + 1;
    }
    None
}

/// True for the built-in Vorcaro's Studio panel and any future "local://"
/// pseudo-services. The frontend catalog uses `id = "vorcaro"`.
fn is_vorcaro_panel(service_id: &str) -> bool {
    service_id == "vorcaro" || service_id.starts_with("vorcaro_")
}

/// True for the built-in SMS panel (native KDE Connect peer, not a web URL).
/// The frontend catalog uses `id = "sms"`.
fn is_sms_panel(service_id: &str) -> bool {
    service_id == "sms" || service_id.starts_with("sms_")
}

/// Service ids that host a WhatsApp Web view we can scrape from.
/// Covers personal + Business plus user-renamed multi-instances.
pub(crate) fn is_whatsapp_service(service_id: &str) -> bool {
    service_id == "whatsapp"
        || service_id == "whatsapp_business"
        || service_id.starts_with("whatsapp_")
}

pub(crate) fn is_telegram_service(service_id: &str) -> bool {
    service_id == "telegram" || service_id.starts_with("telegram_")
}

/// Create a built-in local-asset panel (Vorcaro's Studio, the SMS pane, …) from
/// a bundled frontend HTML file. No chat-service injection scripts, no UA
/// override, no badge monitor — these panels talk to Rust over IPC.
fn create_local_panel(
    app: &AppHandle,
    state: &State<'_, AppState>,
    window: &tauri::Window,
    label: &str,
    asset: &str,
    session_dir: std::path::PathBuf,
) -> Result<(), String> {
    let builder = WebviewBuilder::new(
        label,
        WebviewUrl::App(asset.into()),
    )
    .data_directory(session_dir);

    match window.add_child(
        builder,
        LogicalPosition::new(0.0, 0.0),
        LogicalSize::new(100.0, 100.0),
    ) {
        Ok(wv) => {
            state.created_views.lock().unwrap().insert(label.to_string());
            setup_webview_permissions(&wv);
            Ok(())
        }
        Err(e) => {
            if app.get_webview(label).is_some() {
                state.created_views.lock().unwrap().insert(label.to_string());
                Ok(())
            } else {
                Err(e.to_string())
            }
        }
    }
}

// ── GTK overlay layout (Linux) ───────────────────────────────────
// Positions the shell + service webviews inside the main window. Lives here
// (the webview host) so the IPC commands above can drive collapse/expand
// without an upward dependency on the app crate. The app calls
// `setup_gtk_layout` once during Builder setup.

#[cfg(target_os = "linux")]
use std::cell::RefCell;

#[cfg(target_os = "linux")]
thread_local! {
    static CACHED_VBOX: RefCell<Option<gtk::Box>> = const { RefCell::new(None) };
}

/// Setup GTK horizontal box layout with overlay-style service view positioning.
///
/// Layout strategy:
///   child[0] (shell WebView) → always full window (titlebar + sidebar visible)
///   child[1..] (service views) → overlaid at (SIDEBAR_W, TITLEBAR_H) offset
///
/// WebKitWebView natural size is huge → GtkBox packing cannot shrink it.
/// Only size_allocate override on the GtkBox reliably sets bounds on Wayland.
#[cfg(target_os = "linux")]
pub fn setup_gtk_layout(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use gtk::prelude::*;

    let window = app.get_webview_window("main").ok_or("main window not found")?;
    let vbox: gtk::Box = window.default_vbox()?;
    vbox.set_orientation(gtk::Orientation::Horizontal);
    vbox.set_spacing(0);

    // GTK CSS: dark background matching app theme → fixes edge strips
    let css = gtk::CssProvider::new();
    css.load_from_data(b"window, box { background-color: transparent; }").ok();
    if let Some(screen) = gtk::gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    // Override allocations: shell always full, services overlaid at content offset.
    vbox.connect_size_allocate(|bx, alloc| {
        let children = bx.children();
        if children.is_empty() { return; }

        let x0 = alloc.x();
        let y0 = alloc.y();
        let w  = alloc.width();
        let h  = alloc.height();

        // Shell: full window (titlebar + sidebar always visible)
        children[0].size_allocate(&gtk::Allocation::new(x0, y0, w, h));

        if children.len() < 2 { return; }

        // Services: overlaid on content area (skips sidebar width + titlebar height)
        let svc_x = x0 + SIDEBAR_W;
        let svc_y = y0 + TITLEBAR_H;
        let svc_w = (w - SIDEBAR_W).max(1);
        let svc_h = (h - TITLEBAR_H).max(1);
        for child in &children[1..] {
            child.size_allocate(&gtk::Allocation::new(svc_x, svc_y, svc_w, svc_h));
        }
    });

    CACHED_VBOX.with(|cell| *cell.borrow_mut() = Some(vbox));
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn with_vbox(f: impl FnOnce(&gtk::Box)) {
    CACHED_VBOX.with(|cell| {
        if let Some(ref vbox) = *cell.borrow() {
            f(vbox);
        }
    });
}

/// Shell is always full size now — only trigger resize for GTK to re-apply allocations.
#[cfg(target_os = "linux")]
pub fn collapse_shell_impl(_app: &tauri::AppHandle) {
    use gtk::prelude::*;
    with_vbox(|vbox| vbox.queue_resize());
}

/// Same as collapse — shell stays full size, resize ensures correct child allocations.
#[cfg(target_os = "linux")]
pub fn expand_shell_impl(_app: &tauri::AppHandle) {
    use gtk::prelude::*;
    with_vbox(|vbox| vbox.queue_resize());
}
