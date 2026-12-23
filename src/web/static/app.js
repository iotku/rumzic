// Everything shown comes from tags, file names and websites, so it's only ever set as textContent.

const $ = (selector, parent = document) => parent.querySelector(selector);
const isTrack = (row) => row.kind === 'track' || row.kind === 'link';

let state = null; // of the player, as last received
let receivedAt = 0;

// ---------------------------------------------------------------- helpers

function element(tag, className, text) {
  const result = document.createElement(tag);
  if (className) result.className = className;
  if (text !== undefined) result.textContent = text;
  return result;
}

function time(seconds) {
  const total = Math.max(0, Math.floor(seconds));
  const pad = (number) => String(number).padStart(2, '0');
  const [hours, minutes] = [Math.floor(total / 3600), Math.floor(total / 60) % 60];
  return (hours ? `${hours}:${pad(minutes)}` : `${minutes}`) + `:${pad(total % 60)}`;
}

const count = (number, noun) => `${number} ${noun}${number === 1 ? '' : 's'}`;

// The length of several tracks, + if some of them are unknown
function sum(rows) {
  const total = rows.reduce((total, row) => total + (row.seconds ?? 0), 0);
  return time(total) + (rows.some((row) => row.seconds == null) ? '+' : '');
}

let messageTimer;
function show(text, isError = false) {
  const message = $('#message');
  message.textContent = text;
  message.classList.toggle('error', isError);
  message.hidden = false;
  clearTimeout(messageTimer);
  messageTimer = setTimeout(() => { message.hidden = true; }, isError ? 6000 : 2500);
}

async function request(path, body) {
  const options = body === undefined ? {} : {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  };
  let response;
  try {
    response = await fetch(path, options);
  } catch {
    throw new Error('The bot is not reachable');
  }
  const text = await response.text();
  let result;
  try { result = JSON.parse(text); } catch { result = { error: text }; }
  if (!response.ok) throw new Error(result?.error || `Error ${response.status}`);
  return result;
}

const get = (path, parameters) => {
  const given = Object.entries(parameters).filter(([, value]) => value != null);
  return request(`${path}?${new URLSearchParams(given)}`);
};

// Runs something the user has asked for
async function attempt(action) {
  try { return await action(); } catch (error) { show(error.message, true); }
}
const post = (path, body = {}) => attempt(() => request(path, body));

// ---------------------------------------------------------------- panels

// A list with a cursor and marks. Rows are { key, kind, name, detail, seconds, length, className }.
class Panel {
  constructor(root) {
    this.root = root;
    this.list = $('.list', root);
    this.rows = [];
    this.marks = new Set();
    this.cursor = 0;
    this.empty = '';
    this.list.addEventListener('click', (event) => this.click(event));
    this.list.addEventListener('dblclick', (event) => {
      const row = this.rows[this.indexOf(event)];
      if (row && !event.target.closest('.mark')) this.activate(row);
    });
  }

  canMark(row) { return row.kind !== 'up' && row.kind !== 'artist' && row.kind !== 'station'; }
  activate() {}
  // Whether a single click does the same as pressing enter
  opens() { return false; }

  // Keeps the cursor, marks and position as long as the same rows exist
  set(rows, { reset = false, cursorKey } = {}) {
    const previous = cursorKey ?? (reset ? undefined : this.rows[this.cursor]?.key);
    const top = reset ? 0 : this.list.scrollTop;
    this.rows = rows;
    const keys = new Set(rows.map((row) => row.key));
    this.marks = new Set(reset ? [] : [...this.marks].filter((key) => keys.has(key)));
    const index = rows.findIndex((row) => row.key === previous);
    this.cursor = index >= 0 ? index : Math.max(0, Math.min(reset ? 0 : this.cursor, rows.length - 1));
    this.list.replaceChildren(...(rows.length ? rows.map((row, index) => this.render(row, index)) : [element('div', 'empty', this.empty)]));
    this.list.scrollTop = top;
    this.update();
    if (cursorKey) this.move(this.cursor);
  }

  render(row, index) {
    const result = element('div', `row ${row.className ?? ''}`);
    result.setAttribute('role', 'option');
    result.id = `${this.root.id}-${index}`;
    result.append(element('span', 'mark'), element('span', 'name', row.name));
    if (row.detail) result.append(element('span', 'detail', row.detail));
    result.append(element('span', 'length', row.length ?? (row.seconds == null ? '' : time(row.seconds))));
    result.title = [row.name, row.detail, row.item?.album?.folder].filter(Boolean).join('\n');
    return result;
  }

  // Shows marks and the cursor
  update() {
    this.rows.forEach((row, index) => {
      const item = this.list.children[index];
      const marked = this.marks.has(row.key);
      item.classList.toggle('marked', marked);
      item.classList.toggle('cursor', index === this.cursor);
      item.setAttribute('aria-selected', marked);
      item.firstChild.textContent = marked ? '[x]' : this.canMark(row) ? '[ ]' : row.kind === 'up' ? '' : '·';
    });
    if (this.rows.length) this.list.setAttribute('aria-activedescendant', `${this.root.id}-${this.cursor}`);
    else this.list.removeAttribute('aria-activedescendant');
    const marked = this.rows.filter((row) => this.marks.has(row.key));
    const status = $('.status', this.root);
    status.classList.toggle('marked', marked.length > 0);
    status.textContent = marked.length ? `${marked.length} marked, ${sum(marked)}` : this.summary();
  }

  summary() { return ''; }

  move(index, mark = false) {
    if (!this.rows.length) return;
    const target = Math.max(0, Math.min(index, this.rows.length - 1));
    if (mark) this.markRange(this.cursor, target);
    this.cursor = target;
    this.update();
    this.list.children[target].scrollIntoView({ block: 'nearest' });
  }

  pageSize() {
    return Math.max(1, Math.floor(this.list.clientHeight / (this.list.firstChild?.offsetHeight || 20)) - 1);
  }

  markRange(from, to) {
    for (let index = Math.min(from, to); index <= Math.max(from, to); index++) {
      if (this.canMark(this.rows[index])) this.marks.add(this.rows[index].key);
    }
  }

  toggle(index) {
    const row = this.rows[index];
    if (!row || !this.canMark(row)) return;
    if (!this.marks.delete(row.key)) this.marks.add(row.key);
  }

  markAll(how = 'toggle') {
    const rows = this.rows.filter((row) => this.canMark(row));
    const all = how === 'all' || (how === 'toggle' && rows.some((row) => !this.marks.has(row.key)));
    const keep = how === 'invert' ? (row) => !this.marks.has(row.key) : () => all;
    this.marks = new Set(rows.filter(keep).map((row) => row.key));
    this.update();
  }

  // What an action applies to
  selection() {
    const marked = this.rows.filter((row) => this.marks.has(row.key));
    const current = this.rows[this.cursor];
    return marked.length ? marked : current && this.canMark(current) ? [current] : [];
  }

  indexOf(event) {
    const row = event.target.closest('.row');
    return row ? [...this.list.children].indexOf(row) : -1;
  }

  click(event) {
    const index = this.indexOf(event);
    const row = this.rows[index];
    if (!row) return;
    const isBox = event.target.closest('.mark') && this.canMark(row);
    if (event.shiftKey) {
      this.markRange(this.cursor, index);
    } else if (isBox || event.ctrlKey || event.metaKey || !this.opens(row)) {
      this.toggle(index);
    } else {
      this.cursor = index;
      return this.activate(row);
    }
    this.cursor = index;
    this.update();
  }
}

// ---------------------------------------------------------------- music

const trackRow = (track, inAlbum) => ({
  key: `track:${track.id}`,
  kind: 'track',
  item: { track: track.id },
  name: inAlbum === undefined ? track.file : (inAlbum && track.track ? `${String(track.track).padStart(2, '0')}. ` : '') + track.title,
  detail: inAlbum === undefined ? [track.artist, track.title].filter(Boolean).join(' - ') : track.artist,
  seconds: track.seconds,
});
const albumRow = (album) => ({
  key: `album:${album.folder}\n${album.album}`,
  kind: 'album',
  item: { album: { folder: album.folder, album: album.album } },
  className: 'container',
  name: album.album ? album.name : `${album.name || '/'}/`,
  detail: album.artist,
  artist: album.artist,
  seconds: album.seconds,
});

// Views load rows beginning at an offset, and return whether there are more
const views = {
  folder: (path) => ({
    async load(offset) {
      const listing = await get('api/folder', { path, offset });
      this.heading = listing.path || '/';
      const rows = listing.folders.map((folder) => ({
        key: `folder:${folder.path}`,
        kind: 'folder',
        item: { folder: folder.path },
        className: 'container',
        name: `${folder.name}/`,
        detail: count(folder.tracks, 'track'),
        path: folder.path,
        seconds: folder.seconds,
      }));
      if (offset === 0 && listing.parent != null) {
        rows.unshift({ key: 'up', kind: 'up', name: '..', className: 'container' });
        // Folders may be entered from anywhere, so this isn't necessarily the previous view
        this.up = () => ({ view: views.folder(listing.parent), key: `folder:${listing.path}` });
      }
      return { rows: rows.concat(listing.tracks.map((track) => trackRow(track))), loaded: listing.tracks.length, more: listing.more };
    },
  }),
  tracks: (q) => ({
    heading: `Search: ${q}`,
    async load(offset) {
      const { tracks, more } = await get('api/tracks', { q, offset });
      return { rows: tracks.map((track) => ({ ...trackRow(track, false), detail: `${track.artist} · ${track.album}` })), loaded: tracks.length, more };
    },
  }),
  albums: (q, artist) => ({
    heading: artist ?? (q ? `Albums: ${q}` : 'Albums'),
    async load(offset) {
      const { albums, more } = await get('api/albums', { q, artist, offset });
      // Tells versions of the same album apart
      const title = (album) => `${album.name}\n${album.artist}`.toLowerCase();
      const titles = albums.map(title);
      const isAmbiguous = (album) => titles.indexOf(title(album)) !== titles.lastIndexOf(title(album));
      const rows = albums.map((album) => {
        const row = albumRow(album);
        return isAmbiguous(album) ? { ...row, detail: `${album.artist} · ${album.folder.split('/').pop()}/` } : row;
      });
      return { rows, loaded: albums.length, more };
    },
  }),
  album: (row) => ({
    heading: row.artist ? `${row.artist} - ${row.name}` : row.name,
    async load() {
      const { tracks } = await get('api/album', row.item.album);
      return { rows: tracks.map((track) => trackRow(track, true)), loaded: tracks.length, more: false };
    },
  }),
  artists: (q) => ({
    heading: q ? `Artists: ${q}` : 'Artists',
    async load(offset) {
      const { artists, more } = await get('api/artists', { q, offset });
      const rows = artists.map((artist) => ({
        key: `artist:${artist.name}`,
        kind: 'artist',
        className: 'container',
        name: artist.name || '(unknown)',
        artist: artist.name,
        detail: `${count(artist.albums, 'album')}, ${count(artist.tracks, 'track')}`,
      }));
      return { rows, loaded: artists.length, more };
    },
  }),
  youtube: (query) => ({
    heading: query ? `YouTube: ${query}` : 'YouTube',
    empty: 'Enter something to search for, or the address of a video or playlist.',
    async load() {
      if (!query) return { rows: [], loaded: 0, more: false };
      const { title, entries } = await request('api/lookup', { query });
      if (title) this.heading = title;
      const rows = entries.map((entry, index) => ({
        key: `link:${index}:${entry.url}`,
        kind: 'link',
        item: { link: { url: entry.url, title: entry.title, seconds: entry.seconds } },
        name: entry.title,
        detail: entry.channel,
        seconds: entry.seconds,
        length: entry.seconds == null ? '?' : undefined,
      }));
      return { rows, loaded: rows.length, more: false };
    },
  }),
  radio: (q) => ({
    heading: 'Internet radio',
    async load() {
      const { stations } = await get('api/stations', {});
      const words = q.toLowerCase().split(/\s+/);
      const rows = stations
        .filter((station) => words.every((word) => `${station.name} ${station.genre ?? ''}`.toLowerCase().includes(word)))
        .map((station) => ({ key: `station:${station.id}`, kind: 'station', id: station.id, name: station.name, detail: station.genre }));
      return { rows, loaded: rows.length, more: false };
    },
  }),
};

const tabs = {
  files: { placeholder: 'Search all tracks', search: (q) => (q ? views.tracks(q) : views.folder()) },
  albums: { placeholder: 'Search albums and their artists', search: (q) => views.albums(q) },
  artists: { placeholder: 'Search artists', search: (q) => views.artists(q) },
  youtube: { placeholder: 'Search YouTube, or paste a video or playlist', search: (q) => views.youtube(q) },
  radio: { placeholder: 'Search stations', search: (q) => views.radio(q) },
};
// What each tab shows, with the views to go back to
for (const tab of Object.values(tabs)) Object.assign(tab, { query: '', stack: [] });

class Library extends Panel {
  constructor(root) {
    super(root);
    this.version = 0;
    this.list.addEventListener('scroll', () => {
      const { scrollTop, clientHeight, scrollHeight } = this.list;
      if (scrollTop + clientHeight > scrollHeight - 600) this.loadMore();
    });
  }

  opens(row) { return !isTrack(row) && row.kind !== 'station'; }

  selectTab(name) {
    const tab = tabs[name];
    this.tab = tab;
    this.isRadio = name === 'radio';
    for (const button of this.root.querySelectorAll('[data-tab]')) {
      button.setAttribute('aria-selected', button.dataset.tab === name);
    }
    for (const button of this.root.querySelectorAll('[data-action]')) {
      const { action } = button.dataset;
      button.hidden = action !== 'now' && this.isRadio !== action.endsWith('station');
    }
    $('#query').value = tab.query;
    $('#query').placeholder = tab.placeholder;
    if (!tab.stack.length) tab.stack.push(tab.search(''));
    this.open(tab.stack.at(-1));
  }

  search(query) {
    this.tab.query = query;
    this.tab.stack = [this.tab.search(query)];
    return this.open(this.tab.stack[0]);
  }

  enter(view) {
    this.tab.stack.at(-1).cursorKey = this.rows[this.cursor]?.key;
    this.tab.stack.push(view);
    this.open(view);
  }

  back() {
    const { stack } = this.tab;
    const view = stack.at(-1);
    if (view.up) {
      const up = view.up();
      stack.splice(0, stack.length, up.view);
      up.view.cursorKey = up.key;
    } else if (stack.length > 1) {
      stack.pop();
    } else return;
    this.open(stack.at(-1));
  }

  // Loads rows until there are at least as many as asked for
  async load(view, atLeast = 1) {
    const result = { rows: [], loaded: 0, more: true };
    while (result.more && result.loaded < atLeast) {
      const page = await view.load(result.loaded);
      result.rows.push(...page.rows);
      result.loaded += page.loaded;
      result.more = page.more && page.loaded > 0;
    }
    if (!view.up && this.tab.stack.length > 1) result.rows.unshift({ key: 'up', kind: 'up', name: '..', className: 'container' });
    return result;
  }

  async open(view) {
    const version = ++this.version;
    this.isOutdated = false;
    const tab = this.tab;
    this.view = view;
    if (view.rows) return this.showView(true); // already loaded
    this.isLoading = true;
    this.empty = view.empty && !tab.query ? view.empty : 'Loading…';
    $('.heading', this.root).textContent = view.heading ?? '';
    this.set([], { reset: true });
    try {
      const { rows, loaded, more } = await this.load(view);
      // What's on YouTube is kept, as looking it up again takes a while
      if (view.heading !== undefined && tab === tabs.youtube) view.rows = rows;
      if (version !== this.version) return;
      Object.assign(this, { loaded, more });
      this.pending = rows;
      this.empty = view.empty && !tab.query ? view.empty : tab.query ? 'Nothing found.' : 'There is no local music. Use "rumzic scan" to add some.';
    } catch (error) {
      if (version !== this.version) return;
      this.more = false;
      this.loaded = 0;
      this.pending = [];
      this.empty = error.message;
    }
    this.showView();
    this.finishLoading();
  }

  finishLoading() {
    this.isLoading = false;
    this.update();
    if (this.isOutdated) this.libraryChanged();
  }

  // Shows new tracks without disturbing whoever is looking at the list
  async libraryChanged() {
    if (this.isRadio || this.tab === tabs.youtube) return;
    this.isOutdated = this.isLoading;
    if (this.isLoading) return; // comes back when that's done
    const { version, view } = this;
    this.isLoading = true;
    let result;
    // What's shown stays if this fails, for instance because the folder is gone
    try { result = await this.load(view, Math.max(1, this.loaded)); } catch { }
    if (version !== this.version) return;
    if (result) {
      Object.assign(this, { loaded: result.loaded, more: result.more });
      if (JSON.stringify(result.rows) !== JSON.stringify(this.rows)) this.setInPlace(result.rows);
    }
    this.finishLoading();
  }

  // Rows may be added above, so this keeps the first visible one where it is
  setInPlace(rows) {
    const { list } = this;
    const top = list.scrollTop;
    const offsets = new Map(this.rows.map((row, index) => [row.key, list.children[index].offsetTop]));
    this.set(rows);
    if (top === 0) return;
    const index = rows.findIndex((row) => {
      const previous = offsets.get(row.key);
      return previous !== undefined && previous + list.children[0].offsetHeight > top + list.offsetTop;
    });
    if (index >= 0) list.scrollTop = top + list.children[index].offsetTop - offsets.get(rows[index].key);
  }

  showView(isCached = false) {
    const { view } = this;
    if (isCached) {
      this.isLoading = this.more = false;
      this.empty = 'Nothing found.';
    }
    $('.heading', this.root).textContent = view.heading ?? '';
    this.set(isCached ? view.rows : this.pending, { reset: true, cursorKey: view.cursorKey });
    this.pending = null;
  }

  async loadMore() {
    if (!this.more || this.isLoading) return;
    const version = this.version;
    this.isLoading = true;
    const result = await attempt(() => this.view.load(this.loaded));
    if (version !== this.version) return;
    this.more = result?.more ?? false;
    if (result) {
      this.loaded += result.loaded;
      this.set(this.rows.concat(result.rows));
    }
    this.finishLoading();
  }

  refresh() {
    delete this.view.rows;
    this.view.cursorKey = this.rows[this.cursor]?.key;
    return this.open(this.view);
  }

  summary() {
    if (this.isLoading) return 'Loading…';
    const rows = this.rows.filter((row) => row.kind !== 'up');
    const more = this.more ? '+' : '';
    const timed = rows.some((row) => row.seconds != null) ? `, ${sum(rows)}` : '';
    return `${rows.length}${more} ${rows.length === 1 && !more ? 'entry' : 'entries'}${timed}`;
  }

  activate(row) {
    switch (row.kind) {
      case 'up': return this.back();
      case 'folder': return this.enter(views.folder(row.path));
      case 'album': return this.enter(views.album(row));
      case 'artist': return this.enter(views.albums('', row.artist));
      case 'station': return post('api/stations/play', { id: row.id });
      default: return this.add('end', [row]);
    }
  }

  async add(position, rows = this.selection()) {
    if (this.isRadio) {
      const station = this.rows[this.cursor];
      return station && position === 'now' ? this.activate(station) : undefined;
    }
    if (!rows.length) return show('Mark something first, or move the cursor to a track, album or folder', true);
    const result = await post('api/queue/add', { position, items: rows.map((row) => row.item) });
    if (!result) return;
    show(`Added ${count(result.added, 'track')}${result.full ? ', the queue is full now' : ''}`);
    this.marks.clear();
    this.update();
  }

  async removeStation() {
    const station = this.rows[this.cursor];
    if (!station || !confirm(`Delete the station ${station.name}?`)) return;
    if (await post('api/stations/remove', { id: station.id })) return;
    this.refresh();
  }
}

// ---------------------------------------------------------------- queue

class Queue extends Panel {
  empty = 'The queue is empty.';

  show(queue) {
    this.set(queue.map((track, index) => ({
      key: track.id,
      kind: 'track',
      name: track.title,
      seconds: track.seconds,
      length: track.seconds == null ? '?' : undefined,
      className: index === 0 && !state.station && state.status !== 'stopped' ? 'current' : '',
    })));
    $('.heading', this.root).textContent = state.station ? 'Queue (paused for radio)' : 'Queue';
  }

  summary() {
    if (!this.rows.length) return '';
    return `${count(this.rows.length, 'track')}, ${sum(this.rows)}`;
  }

  activate(row) { return post('api/queue/play', { id: row.key }); }

  ids() { return this.selection().map((row) => row.key); }

  async remove() {
    const ids = this.ids();
    if (!ids.length) return;
    await post('api/queue/remove', { ids });
  }

  shift(direction) {
    const ids = new Set(this.ids());
    if (!ids.size) return;
    const indexes = this.rows.flatMap((row, index) => (ids.has(row.key) ? [index] : []));
    const target = direction < 0 ? indexes[0] - 1 : indexes.at(-1) + 2;
    if (target < 0 || (direction > 0 && indexes.at(-1) === this.rows.length - 1)) return;
    return post('api/queue/move', { ids: [...ids], before: this.rows[target]?.key ?? null });
  }
}

const library = new Library($('#library'));
const queue = new Queue($('#queue'));
const activePanel = () => ($('#queue').contains(document.activeElement) ? queue : library);

// ---------------------------------------------------------------- player

const isStopped = () => !state || state.status === 'stopped';
const elapsed = () => state.elapsed + (state.status === 'playing' ? (performance.now() - receivedAt) / 1000 : 0);
let coverId = null;

function showPlayer() {
  const current = state.station ? null : state.queue[0];
  const { station } = state;
  $('#title').textContent = station ? state.station_title || station.name : current?.title ?? 'Nothing in the queue';
  const status = { stopped: 'Stopped', loading: 'Loading…', playing: 'Playing' }[state.status];
  $('#subtitle').textContent = station ? `${status} · ${station.name}${station.genre ? ` · ${station.genre}` : ''}` : status;
  document.title = isStopped() ? 'rumzic' : `${$('#title').textContent} – rumzic`;
  $('#toggle').textContent = isStopped() ? '▶ Play' : '■ Stop';
  $('#shuffle').setAttribute('aria-pressed', state.shuffle);
  if (document.activeElement !== $('#volume') || !isDragging) showVolume(state.volume);

  const id = !isStopped() && current ? current.id : null;
  if (id !== coverId) {
    coverId = id;
    const cover = $('#cover');
    cover.hidden = true;
    if (id === null) cover.removeAttribute('src');
    else cover.src = `api/cover?id=${id}`;
  }
  showTime();
}

function showTime() {
  if (!state) return;
  const length = state.station ? null : state.queue[0]?.seconds;
  const position = isStopped() ? 0 : elapsed();
  $('#progress').hidden = length == null;
  $('#progress').value = length ? Math.min(1, position / length) : 0;
  $('#clock').textContent = isStopped() && length == null ? '' : time(length ? Math.min(position, length) : position) + (length ? ` / ${time(length)}` : '');
}

function showVolume(volume) {
  $('#volume').value = volume;
  $('#volume-value').textContent = volume;
}

function connect() {
  const events = new EventSource('api/events');
  events.onmessage = (event) => {
    const previous = state;
    state = JSON.parse(event.data);
    receivedAt = performance.now();
    showPlayer();
    const relevant = ({ queue, station, status }) => JSON.stringify([queue, station?.id, status]);
    if (!previous || relevant(previous) !== relevant(state)) queue.show(state.queue);
    if (previous && previous.library !== state.library) library.libraryChanged();
  };
  events.onerror = () => {
    $('#subtitle').textContent = 'Connection lost, trying again…';
    if (state) state.library = null; // the bot counts from the start after a restart
    if (events.readyState === EventSource.CLOSED) setTimeout(connect, 5000);
  };
}

// ---------------------------------------------------------------- input

const actions = {
  help: () => $('#help').showModal(),
  now: () => (activePanel() === queue ? actions.jump() : library.add('now')),
  next: () => (activePanel() === queue ? undefined : library.add('next')),
  add: () => library.add('end'),
  search: () => { $('#query').focus(); $('#query').select(); },
  up: () => queue.shift(-1),
  down: () => queue.shift(1),
  jump: () => { const [row] = queue.selection(); if (row) return queue.activate(row); },
  remove: () => (activePanel() === library && library.isRadio ? library.removeStation() : activePanel() === queue ? queue.remove() : undefined),
  clear: () => { if (state?.queue.length && confirm('Remove everything from the queue?')) return post('api/queue/clear'); },
  toggle: () => post(isStopped() ? 'api/play' : 'api/stop'),
  skip: () => post('api/skip'),
  shuffle: () => post('api/shuffle', { enabled: !state?.shuffle }),
  'new-station': () => { $('#station form').reset(); $('#station').showModal(); },
  'remove-station': () => library.removeStation(),
};

const functionKeys = [
  ['Help', 'help'], ['PlayNow', 'now'], ['PlayNext', 'next'], ['Search', 'search'], ['Add', 'add'],
  ['MoveUp', 'up'], ['Shuffle', 'shuffle'], ['Remove', 'remove'], ['Play/Stop', 'toggle'], ['Skip', 'skip'],
];
functionKeys.forEach(([label, action], index) => {
  const button = element('button', '', String(index + 1));
  button.type = 'button';
  button.tabIndex = -1;
  button.append(element('span', '', label));
  button.addEventListener('mousedown', (event) => event.preventDefault()); // the panel remains active
  button.addEventListener('click', () => actions[action]());
  $('#keys').append(button);
});

const letters = { p: 'now', n: 'next', a: 'add', K: 'up', J: 'down', s: 'toggle', '/': 'search', '?': 'help', Delete: 'remove' };
const tabNames = Object.keys(tabs);

document.addEventListener('keydown', (event) => {
  if (event.altKey || event.ctrlKey || event.metaKey || $('dialog[open]')) return;
  const { key, target } = event;
  const number = /^F(\d+)$/.exec(key)?.[1];
  if (number && functionKeys[number - 1]) {
    event.preventDefault();
    if (!event.repeat || number === '6') actions[event.shiftKey && number === '6' ? 'down' : functionKeys[number - 1][1]]();
    return;
  }
  if (key === 'Escape' && target === $('#query')) return library.list.focus();
  if (target === $('#query') && key === 'ArrowDown') { event.preventDefault(); return library.list.focus(); }
  if (target.matches('input, select, textarea')) return;
  // Buttons keep the usual behavior of these
  if (target.matches('button') && ['Enter', ' ', 'Tab'].includes(key)) return;

  const panel = activePanel();
  const page = panel.pageSize();
  const moves = { ArrowUp: -1, ArrowDown: 1, PageUp: -page, PageDown: page, Home: -Infinity, End: Infinity };
  if (key in moves) panel.move(panel.cursor + moves[key], event.shiftKey);
  else if (key === 'Tab') (panel === library ? queue : library).list.focus();
  else if (key === 'Enter') { const row = panel.rows[panel.cursor]; if (row && !event.repeat) panel.activate(row); }
  else if (key === ' ' || key === 'Insert') { panel.toggle(panel.cursor); panel.move(panel.cursor + 1); }
  else if (key === '+') panel.markAll('all');
  else if (key === '-') panel.markAll('none');
  else if (key === '*') panel.markAll('invert');
  else if ((key === 'Backspace' || key === 'ArrowLeft') && panel === library) library.back();
  else if (tabNames[key - 1]) { library.selectTab(tabNames[key - 1]); library.list.focus(); }
  else if (letters[key] && (!event.repeat || 'JK'.includes(key))) actions[letters[key]]();
  else return;
  event.preventDefault();
});

for (const panel of [library, queue]) {
  $('.tools', panel.root).addEventListener('mousedown', (event) => event.preventDefault());
  $('.tools', panel.root).addEventListener('click', (event) => {
    const action = event.target.closest('button')?.dataset.action;
    if (!action) return;
    if (action === 'all') return panel.markAll();
    if (action === 'now' || action === 'next') return library.add(action);
    if (action === 'remove') return queue.remove();
    actions[action]();
  });
}
$('.tabs').addEventListener('click', (event) => {
  const { tab } = event.target.dataset;
  if (tab) library.selectTab(tab);
});

let searchTimer;
$('#search').addEventListener('submit', (event) => {
  event.preventDefault();
  clearTimeout(searchTimer);
  library.search($('#query').value.trim());
  library.list.focus();
});
// Searching the library is instant, but YouTube shouldn't be asked for each letter
$('#query').addEventListener('input', () => {
  clearTimeout(searchTimer);
  if (library.tab === tabs.youtube) return;
  searchTimer = setTimeout(() => library.search($('#query').value.trim()), 250);
});

$('#toggle').addEventListener('click', actions.toggle);
$('#skip').addEventListener('click', actions.skip);
$('#shuffle').addEventListener('click', actions.shuffle);
let isDragging = false;
$('#volume').addEventListener('input', () => { isDragging = true; $('#volume-value').textContent = $('#volume').value; });
$('#volume').addEventListener('change', async () => {
  await post('api/volume', { volume: Number($('#volume').value) });
  isDragging = false;
});
$('#cover').addEventListener('load', () => { $('#cover').hidden = false; });
$('#cover').addEventListener('error', () => { $('#cover').hidden = true; });

$('#station-cancel').addEventListener('click', () => $('#station').close());
$('#station form').addEventListener('submit', async (event) => {
  event.preventDefault(); // stays open if it fails
  const data = new FormData(event.target);
  const station = Object.fromEntries(['name', 'url', 'genre'].map((name) => [name, data.get(name)]));
  const saved = await post('api/stations', { ...station, use_ytdlp: data.has('use_ytdlp') });
  if (!saved) return;
  $('#station').close();
  library.view.cursorKey = `station:${saved.id}`;
  library.refresh();
});

setInterval(showTime, 500);
library.selectTab('files');
library.list.focus();
connect();
