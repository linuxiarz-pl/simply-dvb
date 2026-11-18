/* simply-dvb – HLS player (hls.js / native HLS in Safari) with its own controls:
 * play/pause, stop, volume, LIVE (jump to the live edge), quality (Auto / Source / 720p /
 * 480p), stats, theatre mode, picture-in-picture and fullscreen. Controls hide after a
 * moment without mouse movement. "Auto" starts with the best quality the browser can
 * decode and steps down when playback keeps stalling. */
(function () {
  'use strict';

  var CODECS = {
    'H.264': 'video/mp4; codecs="avc1.640028"',
    'HEVC': ['video/mp4; codecs="hvc1.1.6.L120.90"', 'video/mp4; codecs="hvc1.1.6.L123.B0"', 'video/mp4; codecs="hev1.1.6.L120.90"', 'video/mp4; codecs="hvc1.2.4.L120.90"'],
    'MPEG-2': null,
    'AAC': 'audio/mp4; codecs="mp4a.40.2"',
    // MPEG-1 Layer II (DVB-T radio/TV sound): MSE decoders handle MP3 only, so browsers
    // get it converted to AAC (cheap: the video is not touched)
    'MP2': null,
    'AC-3': 'audio/mp4; codecs="ac-3"',
    'E-AC-3': 'audio/mp4; codecs="ec-3"',
    'AAC-LATM': null
  };

  function mse() {
    return window.ManagedMediaSource || window.MediaSource;
  }

  function supported(label) {
    if (!label) return true;
    var c = CODECS[label];
    if (c === undefined) return true;
    if (c === null) return false;
    var M = mse();
    if (!M || !M.isTypeSupported) return false;
    var list = Array.isArray(c) ? c : [c];
    for (var i = 0; i < list.length; i++) if (M.isTypeSupported(list[i])) return true;
    return false;
  }

  function list(x) { return Array.isArray(x) ? x : (x ? [x] : []); }
  /** Codec label without the language suffix, e.g. "MP2 (pol)" -> "MP2". */
  function codec(label) { return String(label || '').replace(/ \(.*\)$/, ''); }
  /** True when at least one of the audio tracks can be decoded (or there is no audio info). */
  function audioOk(audio) {
    var a = list(audio).map(codec);
    return !a.length || a.some(supported);
  }

  /**
   * Best profile for this browser: pass, then aac, then h264. Without ffmpeg on the server only
   * "pass" is possible, so it is always tried first.
   */
  function pickProfile(video, audio, transcode) {
    if (transcode === false) return 'pass';
    if (!supported(codec(video))) return 'h264';
    if (!audioOk(audio)) return 'aac';
    return 'pass';
  }

  function tr(x) { return window.I18N ? window.I18N.tr(x) : x; }

  /** Human-readable (translated) explanation why the original stream cannot be decoded here. */
  function explain(video, audio) {
    var parts = [];
    var v = codec(video);
    if (v && !supported(v)) {
      parts.push(tr(v === 'HEVC'
        ? 'This browser reports no HEVC (H.265) support. Chrome/Edge decode it only with hardware acceleration (on Linux: VA-API); Safari plays it natively.'
        : 'This browser reports no support for ' + v + ' video.'));
    }
    if (!audioOk(audio)) parts.push(tr('This browser reports no support for any audio track (' + list(audio).map(codec).join(', ') + ').'));
    return parts.join(' ');
  }

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  // ---------------------------------------------------------------- icons
  function svg(body, fill) {
    return '<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true" ' +
      (fill ? 'fill="currentColor" stroke="none"' : 'fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"') + '>' + body + '</svg>';
  }
  var IC = {
    play: svg('<path d="M7 4.8v14.4c0 .8.9 1.3 1.6.8l11-7.2c.6-.4.6-1.3 0-1.7l-11-7.2C7.9 3.5 7 4 7 4.8z"/>', true),
    pause: svg('<rect x="6" y="4" width="4" height="16" rx="1"/><rect x="14" y="4" width="4" height="16" rx="1"/>', true),
    stop: svg('<rect x="5" y="5" width="14" height="14" rx="2"/>', true),
    vol: svg('<path d="M11 5 6 9H3v6h3l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.4 5.6a9 9 0 0 1 0 12.8"/>'),
    volLow: svg('<path d="M11 5 6 9H3v6h3l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/>'),
    mute: svg('<path d="M11 5 6 9H3v6h3l5 4z"/><path d="m22 9-6 6"/><path d="m16 9 6 6"/>'),
    gear: svg('<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z"/>'),
    theatre: svg('<rect x="2" y="5" width="20" height="14" rx="2"/><path d="M2 15h20"/>'),
    pip: svg('<rect x="2" y="4" width="20" height="16" rx="2"/><rect x="12" y="11" width="8" height="6" rx="1" fill="currentColor"/>'),
    full: svg('<path d="M4 9V4h5"/><path d="M20 9V4h-5"/><path d="M4 15v5h5"/><path d="M20 15v5h-5"/>'),
    exitFull: svg('<path d="M9 4v5H4"/><path d="M15 4v5h5"/><path d="M9 20v-5H4"/><path d="M15 20v-5h5"/>'),
    check: svg('<path d="m5 12 5 5 9-10"/>')
  };

  function store(k, v) {
    try { if (v === undefined) return localStorage.getItem(k); localStorage.setItem(k, v); } catch (e) {}
    return null;
  }

  function fmtTime(s) {
    if (!isFinite(s) || s < 0) s = 0;
    s = Math.floor(s);
    var h = Math.floor(s / 3600), m = Math.floor(s % 3600 / 60), x = s % 60;
    return (h ? h + ':' + (m < 10 ? '0' : '') : '') + m + ':' + (x < 10 ? '0' : '') + x;
  }
  function fmtRate(bps) {
    if (!bps) return '–';
    return bps >= 1e6 ? (bps / 1e6).toFixed(1) + ' Mb/s' : Math.round(bps / 1e3) + ' kb/s';
  }

  /** Quality names shown in the menu and on the gear button. */
  var QNAME = { pass: 'Source', aac: 'Source', h264: '720p', h264_480: '480p' };

  /**
   * opts: { channelId, share, token, video, audio, profile ('auto'|'pass'|'aac'|'h264'|'h264_480'),
   *         src (full playlist URL), live, title, subtitle, transcode, vlcUrl,
   *         onProfile(active), onChoose(choice), onStop(), onTheatre(on), theatre }
   */
  function create(container, opts) {
    container.innerHTML = '';
    container.classList.add('sdvb-player');
    var live = opts.live !== false;
    var video = el('video');
    video.controls = false;
    video.playsInline = true;
    video.autoplay = true;
    var vol = parseFloat(store('sdvb-volume'));
    video.volume = isFinite(vol) ? Math.min(1, Math.max(0, vol)) : 1;
    video.muted = store('sdvb-muted') === '1';
    var overlay = el('div', 'overlay hidden');
    container.appendChild(video);
    container.appendChild(overlay);

    // ------------------------------------------------------------ quality
    var transcode = opts.transcode !== false && !opts.src;
    var hasVideo = !!opts.video;
    var canSource = !hasVideo || supported(codec(opts.video));
    // source = the original video; the sound is converted when the browser cannot decode it
    var sourceProfile = opts.transcode === false ? 'pass' : (audioOk(opts.audio) ? 'pass' : 'aac');
    function levels() {
      var l = [];
      if (canSource || !transcode) l.push(sourceProfile);
      if (transcode && hasVideo) l.push('h264', 'h264_480');
      return l;
    }
    var choice = opts.src ? 'pass' : (opts.profile || 'auto');
    if (choice === 'h264_720') choice = 'h264';
    var profile = choice === 'auto' ? levels()[0] : choice;
    if (!profile) profile = 'pass';

    var hls = null, destroyed = false, retries = 0, startedAt = 0;
    // viewer id: lets the server stop this viewer's previous session at once when the
    // channel or profile changes (frees the tuner and ffmpeg immediately)
    var viewer = Math.random().toString(36).slice(2, 10) + Date.now().toString(36);
    var rate = 0, frags = 0, slowFrags = 0, stalls = [], waitingSince = 0;

    // ------------------------------------------------------------ controls
    var ui = el('div', 'pc');
    ui.innerHTML =
      '<div class="pc-top"><div class="pc-title"></div><div class="pc-sub"></div></div>' +
      '<div class="pc-unmute hidden"></div>' +
      '<div class="pc-menu hidden" role="menu"></div>' +
      '<div class="pc-stats hidden"></div>' +
      '<div class="pc-bottom">' +
        (live ? '' : '<div class="pc-seek"><div class="pc-seek-buf"></div><div class="pc-seek-fill"></div><input type="range" min="0" max="1000" step="1" value="0" aria-label="Seek"></div>') +
        '<div class="pc-row">' +
          '<button class="pc-btn" data-a="play" aria-label="Play"></button>' +
          (opts.onStop ? '<button class="pc-btn" data-a="stop" title="Stop (S)" aria-label="Stop">' + IC.stop + '</button>' : '') +
          '<div class="pc-vol"><button class="pc-btn" data-a="mute" aria-label="Mute"></button><input type="range" min="0" max="1" step="0.02" aria-label="Volume"></div>' +
          (live ? '<button class="pc-live" data-a="live" title="Jump to the live broadcast"><i></i><span>LIVE</span></button><span class="pc-lat"></span>'
                : '<span class="pc-time"></span>') +
          '<span class="pc-space"></span>' +
          '<button class="pc-btn pc-q" data-a="menu" title="Quality and stats" aria-haspopup="menu">' + IC.gear + '<span class="pc-qlabel"></span></button>' +
          (opts.onTheatre ? '<button class="pc-btn" data-a="theatre" title="Theatre mode (T)" aria-label="Theatre mode">' + IC.theatre + '</button>' : '') +
          (document.pictureInPictureEnabled ? '<button class="pc-btn" data-a="pip" title="Picture-in-picture (P)" aria-label="Picture-in-picture">' + IC.pip + '</button>' : '') +
          '<button class="pc-btn" data-a="full" title="Fullscreen (F)" aria-label="Fullscreen"></button>' +
        '</div>' +
      '</div>';
    container.appendChild(ui);
    function q(sel) { return ui.querySelector(sel); }
    var bPlay = q('[data-a=play]'), bMute = q('[data-a=mute]'), volIn = q('.pc-vol input'), bFull = q('[data-a=full]');
    var menu = q('.pc-menu'), stats = q('.pc-stats'), unmute = q('.pc-unmute');
    var showStats = store('sdvb-stats') === '1';
    volIn.value = video.volume;

    function setTitle(t, s) {
      q('.pc-title').textContent = t || '';
      q('.pc-sub').textContent = s || '';
    }
    setTitle(opts.title, opts.subtitle);

    function syncButtons() {
      bPlay.innerHTML = video.paused ? IC.play : IC.pause;
      bPlay.title = tr(video.paused ? 'Play' : 'Pause') + ' (Space)';
      var m = video.muted || video.volume === 0;
      bMute.innerHTML = m ? IC.mute : (video.volume < 0.5 ? IC.volLow : IC.vol);
      bMute.title = tr(m ? 'Unmute' : 'Mute') + ' (M)';
      volIn.value = video.muted ? 0 : video.volume;
      volIn.style.setProperty('--v', (video.muted ? 0 : video.volume) * 100 + '%');
      bFull.innerHTML = document.fullscreenElement === container ? IC.exitFull : IC.full;
      var qb = q('.pc-qlabel');
      if (qb) qb.textContent = opts.src ? '' : (choice === 'auto' ? 'Auto · ' : '') + tr(QNAME[profile] || profile);
      var th = q('[data-a=theatre]');
      if (th) th.classList.toggle('on', !!opts.theatre);
      container.classList.toggle('paused', video.paused);
    }

    function renderMenu() {
      var items = '';
      if (!opts.src) {
        var lv = levels();
        items += '<div class="pc-mh">' + tr('Quality') + '</div>';
        var opt = [['auto', 'Auto' + (choice === 'auto' ? ' (' + tr(QNAME[profile] || profile) + ')' : '')]];
        lv.forEach(function (p) { opt.push([p, QNAME[p] || p]); });
        if (!canSource && transcode) opt.splice(1, 0, ['-', 'Source']);
        opt.forEach(function (o) {
          var dis = o[0] === '-';
          var on = o[0] === choice || (choice !== 'auto' && !dis && QNAME[o[0]] === QNAME[choice] && o[0] !== 'auto');
          items += '<button role="menuitemradio" class="pc-mi' + (on ? ' on' : '') + '"' + (dis ? ' disabled title="' + tr('This browser cannot decode the original video') + '"' : ' data-q="' + o[0] + '"') + '>' +
            '<span class="pc-ck">' + (on ? IC.check : '') + '</span>' + tr(o[1]) +
            (o[0] === 'h264' || o[0] === 'h264_480' ? '<small>' + tr('transcoded') + '</small>' : '') + '</button>';
        });
        if (!transcode && opts.transcode === false && hasVideo) items += '<div class="pc-note">' + tr('Lower qualities need ffmpeg on the server.') + '</div>';
        items += '<div class="pc-sep"></div>';
      }
      items += '<button role="menuitemcheckbox" class="pc-mi' + (showStats ? ' on' : '') + '" data-stats="1"><span class="pc-ck">' + (showStats ? IC.check : '') + '</span>' + tr('Video stats') + '</button>';
      menu.innerHTML = items;
    }
    function toggleMenu(show) {
      var open = show === undefined ? menu.classList.contains('hidden') : show;
      if (open) renderMenu();
      menu.classList.toggle('hidden', !open);
      container.classList.toggle('menu-open', open);
    }
    menu.addEventListener('click', function (e) {
      var b = e.target.closest('button');
      if (!b || b.disabled) return;
      e.stopPropagation();
      if (b.hasAttribute('data-stats')) {
        showStats = !showStats;
        store('sdvb-stats', showStats ? '1' : '0');
        stats.classList.toggle('hidden', !showStats);
        renderStats();
        renderMenu();
        return;
      }
      var c = b.getAttribute('data-q');
      toggleMenu(false);
      if (opts.onChoose) opts.onChoose(c);
      setChoice(c);
    });

    function setChoice(c) {
      choice = c || 'auto';
      var p = choice === 'auto' ? (levels()[0] || 'pass') : choice;
      if (p === profile && hls) { syncButtons(); return; }
      profile = p;
      start();
    }

    // ------------------------------------------------------------ idle hiding
    var idleT = null;
    function wake() {
      container.classList.remove('idle');
      clearTimeout(idleT);
      idleT = setTimeout(function () {
        if (!video.paused && menu.classList.contains('hidden') && !ui.contains(document.activeElement)) container.classList.add('idle');
      }, 2500);
    }
    container.addEventListener('mousemove', wake);
    container.addEventListener('mouseleave', function () { if (!video.paused && menu.classList.contains('hidden')) container.classList.add('idle'); });
    container.addEventListener('touchstart', wake, { passive: true });
    wake();

    // ------------------------------------------------------------ actions
    function togglePlay() {
      if (video.paused) {
        // a long pause in a live stream: continue from the live edge, not from the pause
        if (live && hls && hls.latency > 8 && hls.liveSyncPosition) video.currentTime = hls.liveSyncPosition;
        playNow();
      } else video.pause();
    }
    function goLive() {
      if (hls && hls.liveSyncPosition) video.currentTime = hls.liveSyncPosition;
      else if (video.seekable.length) video.currentTime = video.seekable.end(video.seekable.length - 1) - 2;
      playNow();
    }
    function toggleFull() {
      if (document.fullscreenElement) document.exitFullscreen();
      else if (container.requestFullscreen) container.requestFullscreen();
    }
    function togglePip() {
      if (document.pictureInPictureElement) document.exitPictureInPicture();
      else if (video.requestPictureInPicture) video.requestPictureInPicture().catch(function () {});
    }
    function playNow() {
      var p = video.play();
      if (p && p.catch) p.catch(function () {
        // sound autoplay blocked by the browser: start muted, offer to turn it on (like Twitch)
        if (!video.muted) {
          video.muted = true;
          unmute.classList.remove('hidden');
          unmute.innerHTML = IC.mute + '<span>' + tr('Click to unmute') + '</span>';
          var p2 = video.play();
          if (p2 && p2.catch) p2.catch(function () { status(tr('Click Play to start'), true); });
        } else status(tr('Click Play to start'), true);
      });
    }
    unmute.addEventListener('click', function (e) {
      e.stopPropagation();
      video.muted = false;
      store('sdvb-muted', '0');
      unmute.classList.add('hidden');
    });

    ui.addEventListener('click', function (e) {
      var b = e.target.closest('[data-a]');
      if (!b) {
        // a click on the picture: pause/resume (not on the bars or the menu)
        if (e.target === ui || e.target.classList.contains('pc-top')) {
          if (!menu.classList.contains('hidden')) toggleMenu(false); else togglePlay();
        }
        return;
      }
      e.stopPropagation();
      var a = b.getAttribute('data-a');
      if (a === 'play') togglePlay();
      else if (a === 'stop') opts.onStop();
      else if (a === 'mute') { video.muted = !video.muted; if (!video.muted && video.volume === 0) video.volume = 0.5; }
      else if (a === 'live') goLive();
      else if (a === 'menu') toggleMenu();
      else if (a === 'theatre') { opts.theatre = !opts.theatre; opts.onTheatre(opts.theatre); syncButtons(); }
      else if (a === 'pip') togglePip();
      else if (a === 'full') toggleFull();
    });
    ui.addEventListener('dblclick', function (e) {
      if (e.target === ui || e.target.classList.contains('pc-top')) toggleFull();
    });
    volIn.addEventListener('input', function () {
      video.volume = parseFloat(volIn.value);
      video.muted = video.volume === 0;
    });
    video.addEventListener('volumechange', function () {
      store('sdvb-volume', String(video.volume));
      store('sdvb-muted', video.muted ? '1' : '0');
      if (!video.muted) unmute.classList.add('hidden');
      syncButtons();
    });
    ['play', 'pause'].forEach(function (ev) { video.addEventListener(ev, function () { syncButtons(); wake(); }); });
    function onFs() { syncButtons(); }
    document.addEventListener('fullscreenchange', onFs);
    function onDocClick(e) { if (!container.contains(e.target)) toggleMenu(false); }
    document.addEventListener('click', onDocClick);

    // seek bar of recordings
    var seek = q('.pc-seek input');
    var seeking = false;
    if (seek) {
      seek.addEventListener('input', function () {
        seeking = true;
        if (isFinite(video.duration)) video.currentTime = seek.value / 1000 * video.duration;
      });
      seek.addEventListener('change', function () { seeking = false; });
    }

    // ------------------------------------------------------------ status line, stats
    function status(msg, err, hint) {
      overlay.innerHTML = '';
      if (!msg) { overlay.classList.add('hidden'); return; }
      overlay.classList.remove('hidden');
      overlay.classList.toggle('err', !!err);
      if (!err) overlay.appendChild(el('div', 'spinner'));
      overlay.appendChild(el('div', null, msg));
      if (hint) overlay.appendChild(el('div', 'hint', hint));
      if (err && opts.vlcUrl) {
        var a = el('a', 'btn small', 'Open in VLC');
        if (window.SDVB_ICON) a.innerHTML = window.SDVB_ICON('vlc') + a.innerHTML;
        a.href = opts.vlcUrl;
        a.setAttribute('download', '');
        overlay.appendChild(a);
      }
    }
    /** Final failure: explain codecs and what can be done. */
    function failed(msg) {
      var why = explain(opts.video, opts.audio);
      var hint = why;
      if (opts.transcode === false) hint = (why ? why + ' ' : '') + tr('Install ffmpeg on the server to enable transcoding, or open the channel in VLC.');
      status(tr('Could not play: ' + msg), true, hint);
    }

    function bufferAhead() {
      var b = video.buffered, t = video.currentTime;
      for (var i = 0; i < b.length; i++) if (b.start(i) <= t + 0.1 && b.end(i) >= t) return b.end(i) - t;
      return 0;
    }
    function renderStats() {
      if (!showStats) return;
      var qf = video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null;
      var rows = [
        ['Quality', (choice === 'auto' ? 'Auto · ' : '') + tr(QNAME[profile] || profile) + ' (' + profile + ')'],
        ['Resolution', video.videoWidth ? video.videoWidth + '×' + video.videoHeight : '–'],
        ['Stream bitrate', fmtRate(rate)],
        ['Connection', hls && hls.bandwidthEstimate ? fmtRate(hls.bandwidthEstimate) : '–'],
        ['Buffer', bufferAhead().toFixed(1) + ' s'],
        ['Dropped frames', qf ? qf.droppedVideoFrames + ' / ' + qf.totalVideoFrames : '–']
      ];
      if (live) rows.splice(4, 0, ['Latency', hls && isFinite(hls.latency) ? hls.latency.toFixed(1) + ' s' : '–']);
      stats.innerHTML = rows.map(function (r) { return '<span>' + tr(r[0]) + '</span><b>' + r[1] + '</b>'; }).join('');
    }
    stats.classList.toggle('hidden', !showStats);

    var tick = setInterval(function () {
      if (live) {
        var lat = hls && isFinite(hls.latency) ? hls.latency : null;
        var behind = video.paused || (lat != null && hls.targetLatency && lat > hls.targetLatency + 4);
        var lb = q('.pc-live');
        lb.classList.toggle('behind', !!behind);
        q('.pc-lat').textContent = lat != null && !video.paused ? '−' + lat.toFixed(1) + ' s' : '';
      } else {
        var d = video.duration;
        q('.pc-time').textContent = fmtTime(video.currentTime) + (isFinite(d) ? ' / ' + fmtTime(d) : '');
        if (isFinite(d) && d > 0) {
          if (!seeking) seek.value = Math.round(video.currentTime / d * 1000);
          q('.pc-seek-fill').style.width = video.currentTime / d * 100 + '%';
          var b = video.buffered;
          if (b.length) q('.pc-seek-buf').style.width = b.end(b.length - 1) / d * 100 + '%';
        }
      }
      renderStats();
    }, 500);

    // ------------------------------------------------------------ automatic quality
    /** Auto: one step down (Source → 720p → 480p) when playback cannot keep up. */
    function stepDown(reason) {
      if (choice !== 'auto') return false;
      var lv = levels();
      var i = lv.indexOf(profile);
      if (i < 0 || i + 1 >= lv.length) return false;
      profile = lv[i + 1];
      flash(tr('Auto quality: ') + tr(QNAME[profile]) + (reason ? ' – ' + tr(reason) : ''));
      start();
      return true;
    }
    function flash(text) {
      var f = q('.pc-flash');
      if (!f) { f = el('div', 'pc-flash'); ui.appendChild(f); }
      f.textContent = text;
      f.classList.add('show');
      clearTimeout(f._t);
      f._t = setTimeout(function () { f.classList.remove('show'); }, 3500);
    }
    video.addEventListener('waiting', function () {
      if (!overlay.classList.contains('err')) status(tr('Buffering…'));
      if (startedAt && Date.now() - startedAt > 6000 && !video.seeking) waitingSince = Date.now();
    });
    video.addEventListener('playing', function () {
      status(null);
      if (waitingSince && Date.now() - waitingSince > 700) {
        var t = Date.now();
        stalls = stalls.filter(function (x) { return t - x < 30000; });
        stalls.push(t);
        if (stalls.length >= 2) { stalls = []; stepDown('playback kept stalling'); }
      }
      waitingSince = 0;
    });

    // ------------------------------------------------------------ hls
    function url() {
      if (opts.src) return opts.src;
      var qs = [];
      if (profile !== 'pass') qs.push('profile=' + profile);
      if (opts.share) qs.push('share=' + encodeURIComponent(opts.share));
      if (opts.token) qs.push('token=' + encodeURIComponent(opts.token));
      if (live) qs.push('v=' + viewer);
      return '/hls/' + opts.channelId + '/index.m3u8' + (qs.length ? '?' + qs.join('&') : '');
    }

    /** The browser lacks a codec: original → AAC sound → H.264 video. */
    function codecFallback() {
      if (opts.src || !transcode) return false;
      if (profile === 'pass') {
        sourceProfile = 'aac';
        profile = 'aac';
        return true;
      }
      if (profile === 'aac' && hasVideo) {
        canSource = false;
        profile = 'h264';
        if (choice !== 'auto') choice = 'h264';
        return true;
      }
      return false;
    }

    function leave() {
      if (opts.src || !live) return;
      var u = '/hls/leave?v=' + viewer;
      try { if (!(navigator.sendBeacon && navigator.sendBeacon(u))) fetch(u, { method: 'POST', keepalive: true }); } catch (e) {}
    }
    window.addEventListener('pagehide', leave);

    function teardown() {
      if (hls) { try { hls.destroy(); } catch (e) {} hls = null; }
      video.removeAttribute('src');
      try { video.load(); } catch (e) {}
    }

    function start() {
      teardown();
      if (destroyed) return;
      rate = 0; frags = 0; slowFrags = 0; stalls = []; waitingSince = 0; startedAt = 0;
      if (opts.onProfile) opts.onProfile(profile);
      syncButtons();
      status(tr(live ? 'Tuning and buffering…' : 'Loading recording…'));
      var src = url();
      if (window.Hls && window.Hls.isSupported()) {
        hls = new window.Hls(live ? {
          // low latency: start 2 segments behind the live edge and catch up by playing
          // slightly faster when the player falls behind
          liveSyncDurationCount: 2,
          liveMaxLatencyDurationCount: 6,
          maxLiveSyncPlaybackRate: 1.08,
          maxBufferLength: 12,
          backBufferLength: 20,
          startFragPrefetch: true,
          manifestLoadingTimeOut: 30000,
          manifestLoadingMaxRetry: 3,
          levelLoadingTimeOut: 20000,
          fragLoadingTimeOut: 30000,
          enableWorker: true
        } : { enableWorker: true, backBufferLength: 60 });
        hls.on(window.Hls.Events.MANIFEST_PARSED, function () { playNow(); });
        hls.on(window.Hls.Events.FRAG_BUFFERED, function () {
          status(null);
          retries = 0;
          if (!startedAt) startedAt = Date.now();
        });
        hls.on(window.Hls.Events.FRAG_LOADED, function (_e, d) {
          var f = d.frag, st = f && f.stats;
          if (!f || !st || !f.duration) return;
          var bits = (st.total || st.loaded || 0) * 8;
          var r = bits / f.duration;
          rate = rate ? rate * 0.7 + r * 0.3 : r;
          frags++;
          // the connection is slower than the stream: download takes longer than playback
          var took = st.loading && st.loading.end && st.loading.start ? (st.loading.end - st.loading.start) / 1000 : 0;
          if (frags > 3 && took > f.duration * 1.1) slowFrags++; else slowFrags = 0;
          if (slowFrags >= 4) { slowFrags = 0; stepDown('connection too slow'); }
        });
        hls.on(window.Hls.Events.ERROR, function (_e, data) {
          if (!data.fatal) return;
          var codecProblem = data.type === window.Hls.ErrorTypes.MEDIA_ERROR ||
            /codec|incompatible|bufferAddCodec|addSourceBuffer/i.test(String(data.details) + ' ' + String(data.reason || ''));
          if (codecProblem && codecFallback()) {
            status(tr('Browser lacks the codec – switching to the “' + profile + '” profile…'));
            setTimeout(start, 300);
            return;
          }
          if (data.type === window.Hls.ErrorTypes.MEDIA_ERROR && retries < 2) {
            retries++;
            hls.recoverMediaError();
            return;
          }
          if (data.type === window.Hls.ErrorTypes.NETWORK_ERROR && retries < 4) {
            retries++;
            status(tr('Connection problem – retrying (' + retries + ')…'));
            setTimeout(start, 2000);
            return;
          }
          var msg = (data.response && data.response.data) || data.details || 'playback error';
          failed(String(msg));
        });
        hls.loadSource(src);
        hls.attachMedia(video);
      } else if (video.canPlayType('application/vnd.apple.mpegurl')) {
        video.src = src;
        video.addEventListener('playing', function () { status(null); if (!startedAt) startedAt = Date.now(); }, { once: true });
        video.addEventListener('error', function () {
          if (codecFallback()) { start(); return; }
          failed('the stream');
        }, { once: true });
        playNow();
      } else {
        status(tr('This browser does not support HLS'), true);
      }
    }

    start();

    return {
      video: video,
      get profile() { return profile; },
      get choice() { return choice; },
      setProfile: function (p) { setChoice(p === 'h264_720' ? 'h264' : p); },
      setTitle: setTitle,
      setTheatre: function (on) { opts.theatre = !!on; syncButtons(); },
      togglePlay: togglePlay,
      goLive: goLive,
      destroy: function () {
        destroyed = true;
        clearInterval(tick);
        clearTimeout(idleT);
        teardown();
        leave();
        window.removeEventListener('pagehide', leave);
        document.removeEventListener('fullscreenchange', onFs);
        document.removeEventListener('click', onDocClick);
        container.classList.remove('sdvb-player', 'idle', 'paused', 'menu-open');
        container.innerHTML = '';
      }
    };
  }

  window.SDVB = { createPlayer: create, pickProfile: pickProfile, codecSupported: supported, explain: explain };

  // Public page /watch/<token>
  document.addEventListener('DOMContentLoaded', function () {
    if (!document.body.classList.contains('watch')) return;
    var box = document.getElementById('player');
    if (!box) return;
    create(box, {
      channelId: box.getAttribute('data-channel'),
      share: box.getAttribute('data-share'),
      video: box.getAttribute('data-video'),
      audio: (box.getAttribute('data-audio') || '').split('|').filter(Boolean),
      transcode: box.getAttribute('data-transcode') !== '0',
      title: box.getAttribute('data-title') || '',
      profile: 'auto'
    });
  });
})();
