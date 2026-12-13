<script>
  import { onMount } from 'svelte';

  const maxUpload = 512 * 1024 * 1024;
  const waveform = [13, 21, 35, 50, 29, 67, 89, 51, 36, 70, 94, 77, 41, 24, 45, 80, 57, 32, 52, 67, 38, 23, 36, 17, 10];
  const statusLabels = {
    queued: 'Queued',
    transcribing: 'Preparing Spanish clips',
    needs_translation: 'Translation pending',
    translation_queued: 'Translation queued',
    translating: 'Translating to English',
    translation_failed: 'Translation needs attention',
    failed: 'Processing needs attention',
    ready: 'Ready to practice'
  };

  let items = $state([]);
  let item = $state(null);
  let selectedId = $state(null);
  let clipIndex = $state(0);
  let settings = $state(null);
  let loading = $state(true);
  let uploading = $state(false);
  let connecting = $state(false);
  let retrying = $state(false);
  let accountOpen = $state(false);
  let dragOver = $state(false);
  let notice = $state('');
  let error = $state('');
  let playbackError = $state('');
  let player = $state(null);
  let filePicker = $state(null);
  let playing = $state(false);
  let playPosition = $state(0);
  let spanishOpen = $state(false);
  let englishOpen = $state(false);
  let transcript = $state(null);
  let transcriptSelection = $state(null);
  let selectionTranslation = $state(null);

  let clip = $derived(item?.clips[clipIndex]);
  let clipLength = $derived(clip ? (clip.end_ms - clip.start_ms) / 1000 : 0);
  let busy = false;
  let animation = 0;
  let loadVersion = 0;
  let selectionRequest = null;

  onMount(() => {
    const result = new URLSearchParams(location.hash.slice(1)).get('chatgpt');
    if (result) {
      history.replaceState(null, '', location.pathname + location.search);
      if (result === 'connected') notice = 'ChatGPT connected. English translation will start automatically.';
      if (result === 'declined') error = 'ChatGPT sign-in was canceled.';
      if (result === 'permission') error = 'Connect ChatGPT again and allow Oído to use your plan.';
      if (result === 'failed') error = 'ChatGPT sign-in could not be completed. Try connecting again.';
    }
    refresh();
    const interval = setInterval(refresh, 3000);
    return () => {
      clearInterval(interval);
      cancelAnimationFrame(animation);
      selectionRequest?.abort();
    };
  });

  async function request(path, options) {
    const response = await fetch(path, options);
    if (!response.ok) {
      const data = await response.json().catch(() => null);
      throw new Error(data?.error || 'Could not reach Oído. Check that the server is running.');
    }
    return response.status === 204 ? null : response.json();
  }

  async function refresh() {
    if (busy) return;
    busy = true;
    try {
      const [library, configuration] = await Promise.all([request('/api/media'), request('/api/settings')]);
      items = library;
      settings = configuration;
      if (!selectedId && library.length) {
        await select(library[0].id);
      } else if (selectedId) {
        const id = selectedId;
        const version = loadVersion;
        const details = await request('/api/media/' + id);
        if (selectedId === id && version === loadVersion) item = details;
      }
    } catch (failure) {
      if (loading) error = failure.message;
    } finally {
      busy = false;
      loading = false;
    }
  }

  async function select(id) {
    if (selectedId === id) return;
    resetPlayer();
    item = null;
    selectedId = id;
    clipIndex = 0;
    const version = ++loadVersion;
    try {
      const next = await request('/api/media/' + id);
      if (version === loadVersion) item = next;
    } catch (failure) {
      if (version === loadVersion) error = failure.message;
    }
  }

  async function upload(file) {
    if (!file || uploading || !settings?.deepgram_configured) return;
    error = '';
    notice = '';
    if (file.size > maxUpload) {
      error = 'Choose a file under 512 MiB.';
      return;
    }
    const data = new FormData();
    data.append('file', file);
    uploading = true;
    try {
      const result = await request('/api/media', { method: 'POST', body: data });
      await select(result.id);
      await refresh();
    } catch (failure) {
      error = failure.message;
    } finally {
      uploading = false;
    }
  }

  function chooseFile(event) {
    const file = event.currentTarget.files[0];
    event.currentTarget.value = '';
    upload(file);
  }

  function dropFile(event) {
    event.preventDefault();
    dragOver = false;
    upload(event.dataTransfer.files[0]);
  }

  async function connect() {
    connecting = true;
    error = '';
    try {
      const result = await request('/api/chatgpt/connect', { method: 'POST' });
      location.assign(result.url);
    } catch (failure) {
      error = failure.message;
      connecting = false;
    }
  }

  async function disconnect() {
    connecting = true;
    error = '';
    try {
      const result = await request('/api/chatgpt/disconnect', { method: 'POST' });
      await refresh();
      accountOpen = false;
      notice = result.revoked
        ? 'ChatGPT disconnected.'
        : 'ChatGPT disconnected in Oído. You can revoke its access in ChatGPT Settings.';
    } catch (failure) {
      error = failure.message;
    } finally {
      connecting = false;
    }
  }

  async function retry() {
    const id = item.id;
    retrying = true;
    error = '';
    try {
      await request('/api/media/' + id + '/retry', { method: 'POST' });
      await refresh();
    } catch (failure) {
      error = failure.message;
    } finally {
      retrying = false;
    }
  }

  function chooseClip(index) {
    if (index < 0 || index >= item.clips.length || index === clipIndex) return;
    resetPlayer();
    clipIndex = index;
    if (player?.readyState) player.currentTime = item.clips[index].start_ms / 1000;
  }

  function handleShortcut(event) {
    if (!clip || event.defaultPrevented || event.isComposing || event.repeat ||
        event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;

    const target = event.target;
    if (target instanceof HTMLElement &&
        (target.isContentEditable || target.matches('input, textarea, select'))) return;

    switch (event.key.toLowerCase()) {
      case 'r':
        togglePlay(true);
        break;
      case 't':
        toggleTranscript();
        break;
      case 'n':
        if (!clip.english) return;
        englishOpen = !englishOpen;
        break;
      case 'arrowleft':
        chooseClip(clipIndex - 1);
        break;
      case 'arrowright':
        chooseClip(clipIndex + 1);
        break;
      default:
        return;
    }
    event.preventDefault();
  }

  function toggleTranscript() {
    spanishOpen = !spanishOpen;
    if (!spanishOpen) clearTranscriptSelection();
  }

  function clearTranscriptSelection() {
    selectionRequest?.abort();
    selectionRequest = null;
    transcriptSelection = null;
    selectionTranslation = null;
  }

  function readTranscriptSelection() {
    if (!spanishOpen || !transcript) return;
    const selection = document.getSelection();
    // Keep the last highlight available if focusing the Translate button clears the browser selection.
    if (!selection || selection.isCollapsed || selection.rangeCount !== 1) return;

    const range = selection.getRangeAt(0);
    if (!transcript.contains(range.startContainer) || !transcript.contains(range.endContainer)) return;
    const text = range.toString();
    if (!text.trim()) return;

    // Rust slices the stored transcript by UTF-8 byte offsets.
    const prefix = document.createRange();
    prefix.selectNodeContents(transcript);
    prefix.setEnd(range.startContainer, range.startOffset);
    const encoder = new TextEncoder();
    const start = encoder.encode(prefix.toString()).length;
    const end = start + encoder.encode(text).length;
    if (transcriptSelection?.start === start && transcriptSelection.end === end) return;

    clearTranscriptSelection();
    transcriptSelection = { start, end, text: text.trim() };
  }

  async function translateSelection() {
    if (!transcriptSelection || selectionRequest || !settings?.chatgpt_account) return;
    const { start, end } = transcriptSelection;
    const controller = new AbortController();
    selectionRequest = controller;
    selectionTranslation = { loading: true };
    try {
      const result = await request(`/api/media/${item.id}/clips/${clipIndex}/translate-selection`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ start, end }),
        signal: controller.signal
      });
      if (selectionRequest === controller) selectionTranslation = { english: result.english };
    } catch (failure) {
      if (selectionRequest === controller) selectionTranslation = { error: failure.message };
    } finally {
      if (selectionRequest === controller) selectionRequest = null;
    }
  }

  function resetPlayer() {
    player?.pause();
    cancelAnimationFrame(animation);
    playing = false;
    playPosition = 0;
    spanishOpen = false;
    englishOpen = false;
    clearTranscriptSelection();
    playbackError = '';
  }

  function setStart(event) {
    if (clip) event.currentTarget.currentTime = clip.start_ms / 1000;
  }

  async function togglePlay(replay = false) {
    if (!player || !clip) return;
    if (!replay && !player.paused) {
      player.pause();
      return;
    }
    playbackError = '';
    if (replay || player.currentTime < clip.start_ms / 1000 || player.currentTime >= (clip.end_ms - 30) / 1000) {
      player.currentTime = clip.start_ms / 1000;
      playPosition = 0;
    }
    try {
      await player.play();
    } catch (failure) {
      if (failure.name !== 'AbortError') playbackError = 'This clip could not be played. Try reopening the upload.';
    }
  }

  function syncedPosition() {
    if (!player || !clip) return;
    if (player.currentTime >= clip.end_ms / 1000) player.pause();
    playPosition = Math.max(0, Math.min(clipLength, player.currentTime - clip.start_ms / 1000));
  }

  function tick() {
    syncedPosition();
    if (player && !player.paused) animation = requestAnimationFrame(tick);
  }

  function started() {
    playing = true;
    cancelAnimationFrame(animation);
    animation = requestAnimationFrame(tick);
  }

  function paused() {
    playing = false;
    cancelAnimationFrame(animation);
  }

  function seek(event) {
    if (!player || !clip) return;
    playPosition = Number(event.currentTarget.value);
    player.currentTime = clip.start_ms / 1000 + playPosition;
  }

  function time(value) {
    const seconds = Math.floor(Math.max(0, value));
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.floor(seconds / 60) % 60;
    const rest = String(seconds % 60).padStart(2, '0');
    return hours ? hours + ':' + String(minutes).padStart(2, '0') + ':' + rest : minutes + ':' + rest;
  }
</script>

<svelte:window onkeydown={handleShortcut} />
<svelte:document onselectionchange={readTranscriptSelection} />

<svelte:head>
  <meta name="description" content="Practice Spanish listening with your own audio and video." />
</svelte:head>

<input
  class="visually-hidden"
  type="file"
  id="upload"
  tabindex="-1"
  accept="audio/*,video/*,.m4a,.mkv"
  bind:this={filePicker}
  onchange={chooseFile}
  aria-label="Choose an audio or video file"
/>

<header class="site-header">
  <div class="header-inner">
    <div class="brand">
      <span class="brand-mark" aria-hidden="true"><i></i><i></i><i></i><i></i></span>
      <span>Oído<span class="brand-period">.</span></span>
    </div>
    <span class="language-pair"><span lang="es">Español</span><span aria-hidden="true">→</span> English</span>
    <div class="account">
      <button class="account-toggle" type="button" aria-expanded={accountOpen} onclick={() => accountOpen = !accountOpen}>
        <span class:connected={settings?.chatgpt_account} class="connection-dot"></span>
        ChatGPT<span class="account-chevron" aria-hidden="true">⌄</span>
      </button>
      {#if accountOpen}
        <section class="account-panel" aria-label="ChatGPT connection">
          {#if settings?.chatgpt_account}
            <p>Connected for English translation</p>
            <strong>{settings.chatgpt_account}</strong>
            <div class="account-actions">
              <a href="https://chatgpt.com/#settings/usage" target="_blank" rel="noreferrer">Manage usage</a>
              <button class="text-button" type="button" onclick={disconnect} disabled={connecting}>Disconnect</button>
            </div>
          {:else}
            <p>Connect your ChatGPT plan to translate Spanish clips into English.</p>
            <button class="button button-dark" type="button" onclick={connect} disabled={connecting}>
              {connecting ? 'Opening ChatGPT…' : 'Continue with ChatGPT'}
            </button>
          {/if}
        </section>
      {/if}
    </div>
  </div>
</header>

<main>
  <div class="page-heading">
    <div>
      <h1>Listening library</h1>
      <p>Practice Spanish with your own audio and video.</p>
    </div>
    <button class="button button-primary" type="button" onclick={() => filePicker?.click()} disabled={!settings?.deepgram_configured || uploading}>
      <span class="plus" aria-hidden="true">+</span> {uploading ? 'Uploading…' : 'Add media'}
    </button>
  </div>

  {#if error || notice}
    <div class:error-notice={error} class="notice" role={error ? 'alert' : 'status'}>
      <span>{error || notice}</span>
      <button type="button" class="icon-button" aria-label="Dismiss message" onclick={() => { error = ''; notice = ''; }}>×</button>
    </div>
  {/if}

  {#if settings && !settings.deepgram_configured}
    <div class="notice setup">Set <code>DEEPGRAM_API_KEY</code> in <code>.env</code> and restart Oído to add media.</div>
  {/if}

  <div class="workspace">
    <aside class="library" aria-label="Media library">
      <div class="library-heading"><h2>Your media</h2><span>{items.length} {items.length === 1 ? 'item' : 'items'}</span></div>
      {#if items.length}
        <ul class="media-list">
          {#each items as entry (entry.id)}
            <li>
              <button type="button" class:active={entry.id === selectedId} class="media-row" aria-pressed={entry.id === selectedId} onclick={() => select(entry.id)}>
                <span class="media-icon" aria-hidden="true">{entry.kind === 'video' ? '▸' : '♫'}</span>
                <span class="media-label">
                  <strong>{entry.title}</strong>
                  <span>{entry.clip_count ? entry.clip_count + (entry.clip_count === 1 ? ' clip' : ' clips') + ' · ' : ''}{entry.status === 'ready' && entry.duration_ms ? time(entry.duration_ms / 1000) : statusLabels[entry.status]}</span>
                </span>
                <span class="row-arrow" aria-hidden="true">›</span>
              </button>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="library-empty">{loading ? 'Loading library…' : 'Your uploads will appear here.'}</p>
      {/if}
    </aside>

    {#if item && clip}
      <section class="practice" aria-label="Clip practice">
        <div class="practice-header">
          <div>
            <h2>{item.title}</h2>
            <p>Clip {clipIndex + 1} of {item.clips.length} <span>·</span> {time(clip.start_ms / 1000)}–{time(clip.end_ms / 1000)}</p>
          </div>
          <div class="navigation">
            <button type="button" class="icon-button nav-button" disabled={clipIndex === 0} aria-label="Previous clip" aria-keyshortcuts="ArrowLeft" title="Previous clip (←)" onclick={() => chooseClip(clipIndex - 1)}>←</button>
            <button type="button" class="icon-button nav-button" disabled={clipIndex + 1 === item.clips.length} aria-label="Next clip" aria-keyshortcuts="ArrowRight" title="Next clip (→)" onclick={() => chooseClip(clipIndex + 1)}>→</button>
          </div>
        </div>

        {#key item.id}
          <div class="player">
            {#if item.kind === 'video'}
              <!-- svelte-ignore a11y_media_has_caption (The learner can reveal the adjacent transcript.) -->
              <video
                src={'/api/media/' + item.id + '/file'}
                bind:this={player}
                preload="metadata"
                playsinline
                aria-label="Practice video"
                onloadedmetadata={setStart}
                ontimeupdate={syncedPosition}
                onplay={started}
                onpause={paused}
                onerror={() => playbackError = 'This video could not be played.'}
              ></video>
            {:else}
              <audio
                src={'/api/media/' + item.id + '/file'}
                bind:this={player}
                preload="metadata"
                onloadedmetadata={setStart}
                ontimeupdate={syncedPosition}
                onplay={started}
                onpause={paused}
                onerror={() => playbackError = 'This audio could not be played.'}
              ></audio>
              <div class="audio-art" aria-hidden="true">
                {#each waveform as bar, index}
                  <i style:--bar={bar + '%'} class:heard={index / waveform.length < playPosition / clipLength}></i>
                {/each}
              </div>
            {/if}
            <div class="player-controls">
              <button type="button" class="play" aria-label={playing ? 'Pause clip' : 'Play clip'} onclick={() => togglePlay()}>
                <span class:pause={playing} class="play-symbol" aria-hidden="true"></span>
              </button>
              <div class="timeline">
                <input type="range" aria-label="Clip playback position" min="0" max={clipLength} step="0.01" value={playPosition} oninput={seek} />
                <div class="timeline-times"><span>{time(playPosition)}</span><span>{time(clipLength)}</span></div>
              </div>
              <button type="button" class="replay" aria-keyshortcuts="R" title="Replay (R)" onclick={() => togglePlay(true)}><span aria-hidden="true">↻</span> Replay</button>
            </div>
          </div>
        {/key}
        {#if playbackError}<p class="error-text" role="alert">{playbackError}</p>{/if}

        <div class="reveal-grid">
          <div class="reveal-card">
            <span class="language-label" lang="es">Español</span>
            <h3>Transcript</h3>
            <button type="button" class="reveal-button" aria-expanded={spanishOpen} aria-controls="spanish-text" aria-keyshortcuts="T" title={spanishOpen ? 'Hide transcript (T)' : 'Reveal transcript (T)'} onclick={toggleTranscript}>
              {spanishOpen ? 'Hide transcript' : 'Reveal transcript'} <span aria-hidden="true">{spanishOpen ? '−' : '+'}</span>
            </button>
            <div id="spanish-text" hidden={!spanishOpen}>
              <p lang="es" bind:this={transcript}>{clip.spanish}</p>
              {#if spanishOpen}
                <div class="selection-tools">
                  {#if transcriptSelection && !settings?.chatgpt_account}
                    <button type="button" class="button button-dark" onclick={connect} disabled={connecting}>Connect ChatGPT to translate</button>
                  {:else}
                    <button type="button" class="button button-dark" onclick={translateSelection} disabled={!transcriptSelection || selectionTranslation?.loading || selectionTranslation?.english}>
                      Translate selection
                    </button>
                  {/if}
                  {#if transcriptSelection}
                    <p class="selection-excerpt"><q lang="es">{transcriptSelection.text}</q></p>
                  {:else}
                    <p class="pending-text">Highlight a word or phrase to translate it.</p>
                  {/if}
                  <div aria-live="polite">
                    {#if selectionTranslation?.loading}
                      <p class="pending-text">Translating selection…</p>
                    {:else if selectionTranslation?.english}
                      <p>{selectionTranslation.english}</p>
                    {:else if selectionTranslation?.error}
                      <p class="error-text">{selectionTranslation.error}</p>
                    {/if}
                  </div>
                </div>
              {/if}
            </div>
          </div>
          <div class="reveal-card">
            <span class="language-label">English</span>
            <h3>Translation</h3>
            {#if clip.english}
              <button type="button" class="reveal-button" aria-expanded={englishOpen} aria-controls="english-text" aria-keyshortcuts="N" title={englishOpen ? 'Hide translation (N)' : 'Reveal translation (N)'} onclick={() => englishOpen = !englishOpen}>
                {englishOpen ? 'Hide translation' : 'Reveal translation'} <span aria-hidden="true">{englishOpen ? '−' : '+'}</span>
              </button>
              <div id="english-text" hidden={!englishOpen}><p>{clip.english}</p></div>
            {:else if !settings?.chatgpt_account}
              <button type="button" class="reveal-button" onclick={connect} disabled={connecting}>Continue with ChatGPT <span aria-hidden="true">↗</span></button>
            {:else if item.status === 'translation_failed'}
              <button type="button" class="reveal-button" onclick={retry} disabled={retrying}>Retry translation <span aria-hidden="true">↻</span></button>
            {:else}
              <p class="pending-text" role="status">{statusLabels[item.status]}</p>
            {/if}
            {#if !clip.english && item.error}<p class="error-text">{item.error}</p>{/if}
          </div>
        </div>

        <div class="clip-strip">
          <h3>Clips</h3>
          <div class="clip-buttons">
            {#each item.clips as segment, index (index)}
              <button class:current={index === clipIndex} type="button" aria-pressed={index === clipIndex} aria-label={'Clip ' + (index + 1) + ' at ' + time(segment.start_ms / 1000)} onclick={() => chooseClip(index)}>{index + 1}</button>
            {/each}
          </div>
        </div>
      </section>
    {:else if item}
      <section class="empty-card" aria-live="polite">
        <div class="empty-art" aria-hidden="true"><span></span><span></span><span></span><span></span><span></span><span></span><span></span></div>
        <h2>{item.title}</h2>
        <p>{statusLabels[item.status]}</p>
        {#if item.error}<p class="error-text">{item.error}</p>{/if}
        {#if item.status === 'failed'}
          <button type="button" class="button button-dark" onclick={retry} disabled={retrying || !settings?.deepgram_configured}>Retry processing</button>
        {/if}
      </section>
    {:else}
      <section class:drag-over={dragOver} class="empty-card dropzone" aria-label="Add media">
        <button
          class="drop-target"
          type="button"
          onclick={() => filePicker?.click()}
          ondragover={(event) => { event.preventDefault(); if (settings?.deepgram_configured) dragOver = true; }}
          ondragleave={() => dragOver = false}
          ondrop={dropFile}
          disabled={!settings?.deepgram_configured || uploading}
          aria-label="Choose an audio or video file"
        >
          <span class="empty-art" aria-hidden="true"><i></i><i></i><i></i><i></i><i></i><i></i><i></i></span>
          <span class="empty-title">{selectedId || loading ? 'Opening your library…' : 'Add your first recording'}</span>
          {#if !selectedId && !loading}
            <span class="empty-copy">Drag in an audio or video file, or click to browse.</span>
            <span class="file-limit">Up to 512 MiB</span>
          {/if}
        </button>
      </section>
    {/if}
  </div>
</main>
