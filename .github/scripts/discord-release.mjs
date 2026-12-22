#!/usr/bin/env node
// GitHub releases -> Discord webhook. Everything shown in Discord is in English.
// Zero dependencies (Node 18+). Runs inside GitHub Actions, see .github/workflows/discord-release.yml
//
// Reports a NEW release (tag, target, title, notes, pictures, attached files) and every UPDATE of a release
// (what changed in the title / tag / notes, and which files were added or replaced).
//
// Environment:
//   DISCORD_WEBHOOK_URL   required (repository secret)
//   GITHUB_TOKEN          lets the script re-read the release (fresh file list) and the "latest" flag
//   TEST_TAG              manual run only: replay the notification of an existing release (tag name, or "latest")
//   ASSET_WAIT_SECONDS    wait up to this long for files that a CI job uploads right after publishing (default 0, max 120)
//   NEW_FILE_MINUTES      files created/updated within this many minutes of an edit are marked NEW (default 15)
//   DRY_RUN=1             print the Discord payload instead of sending it
//   ALLOW_ANY_WEBHOOK_URL=1   skip the "looks like a Discord URL" check (local tests)
import { readFileSync } from 'node:fs';

const env = process.env;
const API = (env.GITHUB_API_URL || 'https://api.github.com').replace(/\/$/, '');
const num = (v, d) => { const n = parseInt(v, 10); return Number.isFinite(n) && n >= 0 ? n : d; };
const NEW_MS = num(env.NEW_FILE_MINUTES, 15) * 60_000;
const BUDGET = 5800;   // Discord allows 6000 characters over all embeds of one message
const COLORS = { published: 0xd29922, edited: 0x2f81f7, deleted: 0xf85149, test: 0x768390, pre: 0xf0883e };

// ------------------------------------------------------------------ helpers
export const clip = (s, n) => { s = String(s ?? ''); return s.length <= n ? s : s.slice(0, Math.max(0, n - 1)).trimEnd() + '…'; };
const plural = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`;
const link = (t, u) => (u ? `[${String(t).replace(/[\[\]]/g, '')}](${String(u).replace(/\(/g, '%28').replace(/\)/g, '%29')})` : String(t));
const code = (s) => '`' + String(s).replace(/`/g, "'") + '`';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const size = (b) => { if (!(b >= 0)) return '?'; const u = ['B', 'KB', 'MB', 'GB']; let i = 0; let n = b; while (n >= 1024 && i < 3) { n /= 1024; i++; } return `${i === 0 ? n : n.toFixed(n >= 100 ? 0 : 1)} ${u[i]}`; };
export const embedSize = (e) => (e.title || '').length + (e.description || '').length + (e.footer?.text || '').length + (e.author?.name || '').length
  + (e.fields || []).reduce((a, f) => a + f.name.length + f.value.length, 0);
const total = (embeds) => embeds.reduce((a, e) => a + embedSize(e), 0);

async function ghJson(path) {
  try {
    const headers = { Accept: 'application/vnd.github+json', 'User-Agent': 'discord-release', 'X-GitHub-Api-Version': '2022-11-28' };
    if (env.GITHUB_TOKEN) headers.Authorization = `Bearer ${env.GITHUB_TOKEN}`;
    const r = await fetch(API + path, { headers });
    if (!r.ok) { console.log(`::notice::GitHub API ${path} answered ${r.status}, using the data from the event instead`); return null; }
    return await r.json();
  } catch (e) { console.log(`::notice::GitHub API unreachable (${e.message}), using the data from the event instead`); return null; }
}

// ------------------------------------------------------------------ release notes: text and pictures
const IMG_EXT = /\.(png|jpe?g|gif|webp|bmp)$/i;
const NOT_IMG_EXT = /\.(mp4|mov|webm|m4v|zip|gz|7z|rar|pdf|svg|exe|msi|dmg|apk|json|txt)$/i;
const extOf = (u) => { try { return new URL(u).pathname; } catch { return ''; } };

/** every picture the notes show: ![alt](url), <img src="url"> and bare github.com/user-attachments links */
export function extractImages(md) {
  const t = String(md || '').replace(/\[!\[[^\]]*\]\([^)]*\)\]\([^)]*\)/g, '');   // badges are decoration, not pictures
  const urls = [];
  for (const m of t.matchAll(/!\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+["'][^"']*["'])?\s*\)/g)) urls.push(m[1]);
  for (const m of t.matchAll(/<img\b[^>]*?\bsrc\s*=\s*["']([^"']+)["']/gi)) urls.push(m[1]);
  for (const m of t.matchAll(/^\s*(https:\/\/github\.com\/user-attachments\/(?:assets|files)\/[\w./-]+)\s*$/gim)) urls.push(m[1]);
  return [...new Set(urls.map((u) => u.replace(/&amp;/g, '&')).filter((u) => /^https?:\/\//i.test(u)))];
}

/** Discord can only show real pictures: keep jpg/png/gif/webp, drop videos / svg, and ask the server about links without an extension */
async function isPicture(url) {
  const path = extOf(url);
  if (IMG_EXT.test(path)) return true;
  if (NOT_IMG_EXT.test(path)) return false;
  try {
    const r = await fetch(url, { method: 'HEAD', redirect: 'follow', signal: AbortSignal.timeout(6000) });
    const ct = (r.headers.get('content-type') || '').toLowerCase();
    if (!r.ok || !ct) return true;   // cannot tell: try it
    return ct.startsWith('image/') && !ct.includes('svg');
  } catch { return true; }
}

/** release notes as Discord-friendly text: pictures and badges are shown separately, HTML is removed */
export function cleanNotes(md) {
  let t = String(md || '').replace(/\r\n/g, '\n');
  t = t.replace(/<!--[\s\S]*?-->/g, '');
  t = t.replace(/\[!\[[^\]]*\]\([^)]*\)\]\([^)]*\)/g, '');                       // badges: [![x](img)](link)
  t = t.replace(/!\[[^\]]*\]\([^)]*\)/g, '');                                      // ![alt](url)
  t = t.replace(/<img\b[^>]*>/gi, '');
  t = t.replace(/^\s*https:\/\/github\.com\/user-attachments\/(?:assets|files)\/[\w./-]+\s*$/gim, '');
  t = t.replace(/<br\s*\/?>/gi, '\n');
  t = t.replace(/<\/?[a-zA-Z][a-zA-Z0-9-]*(?:\s[^>]*)?\/?>/g, '');                // other tags (<details>, <p>, ...) but not <https://autolinks>
  t = t.replace(/[ \t]+\n/g, '\n').replace(/\n{3,}/g, '\n\n').trim();
  return t;
}

/** short diff of two note texts: lines that appeared (+) and disappeared (−) */
export function noteDiff(oldText, newText, maxLines = 8) {
  const lines = (s) => String(s || '').replace(/\r\n/g, '\n').split('\n').map((l) => l.trimEnd()).filter((l) => l.trim());
  const a = lines(oldText), b = lines(newText);
  const A = new Set(a), B = new Set(b);
  const out = [
    ...a.filter((l) => !B.has(l)).map((l) => `- ${clip(l, 110)}`),
    ...b.filter((l) => !A.has(l)).map((l) => `+ ${clip(l, 110)}`),
  ];
  if (!out.length) return '';
  const shown = out.slice(0, maxLines);
  if (out.length > shown.length) shown.push(`… ${out.length - shown.length} more changed line(s)`);
  return shown.join('\n').replace(/```/g, "'''");
}

// ------------------------------------------------------------------ Discord delivery
async function send(body) {
  if (env.DRY_RUN) { console.log(JSON.stringify(body, null, 2)); return; }
  const url = (env.DISCORD_WEBHOOK_URL || '').trim();
  for (let attempt = 1; attempt <= 4; attempt++) {
    let r;
    try { r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }); }
    catch (e) { if (attempt === 4) throw new Error(`Discord is unreachable: ${e.message}`); await sleep(1000 * attempt); continue; }
    if (r.ok) return;
    const text = await r.text().catch(() => '');
    if (r.status === 429 && attempt < 4) {
      let wait = 2; try { wait = Number(JSON.parse(text).retry_after) || 2; } catch { /* default */ }
      console.log(`::notice::Discord rate limit, waiting ${wait}s`);
      await sleep(Math.min(wait, 30) * 1000 + 100); continue;
    }
    if (r.status >= 500 && attempt < 4) { await sleep(1000 * attempt); continue; }
    throw new Error(`Discord answered ${r.status}: ${clip(text, 300)}`);   // the webhook URL is never printed
  }
}
const wrap = (content, embeds) => ({
  username: 'GitHub Releases', avatar_url: 'https://github.com/github.png',
  content: clip(content, 300), embeds,
  allowed_mentions: { parse: [] },   // "@everyone" in release notes must never ping anybody
});

// ------------------------------------------------------------------ the release message
const tagUrl = (repo, tag) => `${repo.html_url}/releases/tag/${encodeURIComponent(tag)}`;
function targetField(repo, target) {
  const t = String(target || '').trim() || repo.default_branch || 'default branch';
  if (/^[0-9a-f]{40}$/i.test(t)) return link(code(t.slice(0, 7)), `${repo.html_url}/commit/${t}`) + ' (commit)';
  return link(code(clip(t, 80)), `${repo.html_url}/tree/${t.split('/').map(encodeURIComponent).join('/')}`) + ' (branch)';
}

/** one line per file; stops before the 1024 character limit of a Discord field and says how many files are not shown */
export function fileLines(assets, limit, fresh, releaseAuthor, maxChars = 980) {
  const line = (a, plain) => {
    const bits = [size(a.size)];
    if (a.download_count > 0) bits.push(`⬇ ${a.download_count}`);
    if (a.uploader?.login && a.uploader.login !== releaseAuthor) bits.push(`by ${a.uploader.login}`);
    return `📦 ${plain ? code(clip(a.name, 70)) : link(clip(a.name, 70), a.browser_download_url)} · ${bits.join(' · ')}${fresh(a) ? ' 🆕' : ''}`;
  };
  const out = [];
  let used = 0;
  for (const a of assets.slice(0, limit)) {
    let l = line(a, false);
    if (l.length > maxChars - 40) l = line(a, true);   // absurdly long download link: show the name only
    if (used + l.length + 1 > maxChars - 40) break;     // keep room for the "and N more" line
    out.push(l); used += l.length + 1;
  }
  const hidden = assets.length - out.length;
  if (hidden > 0) out.push(`…and ${plural(hidden, 'more file')}`);
  return out.join('\n');
}

function buildEmbeds(ctx, lim) {
  const { r, repo, kind, s, assets, images, notes, changes, isLatest, fresh } = ctx;
  const name = r.name || r.tag_name;
  const color = kind === 'edited' ? COLORS.edited : kind === 'test' ? COLORS.test : r.prerelease ? COLORS.pre : COLORS.published;
  const heading = { published: 'New release', edited: 'Release updated', test: 'Preview' }[kind];
  const icon = { published: '🚀', edited: '✏️', test: '🧪' }[kind];
  const author = r.author || s;
  const fields = [
    { name: 'Tag', value: link(code(clip(r.tag_name, 80)), tagUrl(repo, r.tag_name)), inline: true },
    { name: 'Target', value: clip(targetField(repo, r.target_commitish), 200), inline: true },
    { name: 'Type', value: r.prerelease ? 'Pre-release' : isLatest ? 'Latest release' : 'Release', inline: true },
    { name: kind === 'edited' ? 'Updated by' : 'Published by', value: link(s.login || author.login, s.html_url || author.html_url), inline: true },
  ];
  if (kind === 'edited') {
    const ch = changes.length ? changes.join('\n') : 'Release details or files were updated.';
    fields.push({ name: 'What changed', value: clip(ch, 1000), inline: false });
  }
  if (assets.length) {
    const sum = assets.reduce((a, f) => a + (f.size || 0), 0);
    const newCount = kind === 'edited' ? assets.filter(fresh).length : 0;
    fields.push({ name: clip(`Files — ${plural(assets.length, 'file')} · ${size(sum)}${newCount ? ` · ${newCount} new` : ''}`, 250), value: clip(fileLines(assets, lim.files, fresh, author.login), 1000), inline: false });
  } else {
    fields.push({ name: 'Files', value: 'No files attached', inline: false });
  }
  const zip = `${repo.html_url}/archive/refs/tags/${encodeURIComponent(r.tag_name)}`;
  fields.push({ name: 'Source code', value: `${link('zip', zip + '.zip')} · ${link('tar.gz', zip + '.tar.gz')}`, inline: false });

  const main = {
    color, title: clip(`${icon} ${heading}: ${name}${r.prerelease ? ' (pre-release)' : ''}`, 250), url: r.html_url,
    author: { name: clip(author.login || 'unknown', 100), url: author.html_url, icon_url: author.avatar_url },   // profile picture of the release author
    fields, footer: { text: clip(`${repo.full_name} • ${kind === 'edited' ? 'updated' : 'published'}`, 100) },
    timestamp: (kind === 'edited' ? r.updated_at : r.published_at) || r.created_at || new Date().toISOString(),
  };
  if (author.avatar_url) main.thumbnail = { url: author.avatar_url };
  if (notes && lim.desc > 0) main.description = clip(notes, lim.desc) + (notes.length > lim.desc ? `\n\n${link('Read the full release notes', r.html_url)}` : '');
  const embeds = [main];
  // pictures: Discord shows several embeds with the same url as one gallery (up to 4 pictures)
  images.slice(0, 4).forEach((u, i) => { if (i === 0) main.image = { url: u }; else embeds.push({ color, url: r.html_url, image: { url: u } }); });
  return embeds;
}

async function releaseMessage(p, kind) {
  const repo = p.repository, s = p.sender || {};
  let r = p.release;
  const read = async () => { const f = await ghJson(`/repos/${repo.full_name}/releases/${r.id}`); if (f?.id) r = f; };
  await read();   // the event may be older than the last uploaded file
  const wait = Math.min(num(env.ASSET_WAIT_SECONDS, 0), 120);
  if (kind === 'published' && wait > 0 && !(r.assets || []).length) {
    for (let waited = 0; waited < wait && !(r.assets || []).length; waited += 10) { await sleep(10_000); await read(); }
  }
  if (r.draft) { console.log('Draft release: not announced.'); return null; }
  const latest = await ghJson(`/repos/${repo.full_name}/releases/latest`);
  const assets = (r.assets || []).filter((a) => a.state !== 'starter' && a.state !== 'new');
  const notes = cleanNotes(r.body);

  // pictures: the ones in the notes first, then image files attached to the release (public repositories only)
  let cand = extractImages(r.body);
  if (!repo.private) cand.push(...assets.filter((a) => /^image\/(png|jpeg|gif|webp)/.test(a.content_type || '') || IMG_EXT.test(a.name)).map((a) => a.browser_download_url));
  const images = [];
  for (const u of [...new Set(cand)]) { if (images.length >= 4) break; if (await isPicture(u)) images.push(u); }

  // what changed (edited events carry the previous values)
  const changes = [];
  const c = p.changes || {};
  if (c.name) changes.push(`Title: ${code(clip(c.name.from || '(none)', 80))} → ${code(clip(r.name || '(none)', 80))}`);
  if (c.tag_name) changes.push(`Tag: ${code(clip(c.tag_name.from, 60))} → ${code(clip(r.tag_name, 60))}`);
  if (c.target_commitish) changes.push(`Target: ${code(clip(c.target_commitish.from, 60))} → ${code(clip(r.target_commitish, 60))}`);
  if (c.make_latest) changes.push('Marked as the latest release');
  if (c.body) {
    const d = noteDiff(cleanNotes(c.body.from), cleanNotes(r.body));
    changes.push(d ? `Release notes edited:\n\`\`\`diff\n${d}\n\`\`\`` : 'Release notes edited');
    const before = new Set(extractImages(c.body.from)), after = new Set(extractImages(r.body));
    const plus = [...after].filter((u) => !before.has(u)).length, minus = [...before].filter((u) => !after.has(u)).length;
    if (plus || minus) changes.push(`Pictures in the notes: ${plus ? `${plus} added` : ''}${plus && minus ? ', ' : ''}${minus ? `${minus} removed` : ''}`);
  }
  const cutoff = Date.now() - NEW_MS;
  const fresh = (a) => kind === 'edited' && Date.parse(a.updated_at || a.created_at || 0) >= cutoff;
  if (kind === 'edited') {
    const nf = assets.filter(fresh);
    if (nf.length) changes.push(`Files added or replaced: ${nf.slice(0, 6).map((a) => code(clip(a.name, 40))).join(', ')}${nf.length > 6 ? ` and ${nf.length - 6} more` : ''}`);
  }

  const ctx = { r, repo, kind, s, assets, images, notes, changes, isLatest: latest?.id === r.id, fresh };
  // shrink until everything fits into Discord's 6000 characters
  let embeds = [];
  for (const lim of [{ desc: 3000, files: 15 }, { desc: 1800, files: 10 }, { desc: 900, files: 6 }, { desc: 400, files: 3 }, { desc: 0, files: 2 }]) {
    embeds = buildEmbeds(ctx, lim);
    if (total(embeds) <= BUDGET) break;
  }
  const name = r.name || r.tag_name;
  const who = s.login || r.author?.login || 'someone';
  const lead = kind === 'edited' ? `✏️ **${who}** updated release **${name}** (${r.tag_name}) in **${repo.full_name}**`
    : kind === 'test' ? `🧪 Preview of release **${name}** (${r.tag_name}) in **${repo.full_name}**`
      : `🚀 **${who}** published release **${name}** (${r.tag_name}) in **${repo.full_name}**`;
  return wrap(lead, embeds);
}

function deletedMessage(p) {
  const r = p.release, repo = p.repository, s = p.sender || {};
  return wrap(`🗑️ **${s.login}** deleted release **${r.name || r.tag_name}** in **${repo.full_name}**`, [{
    color: COLORS.deleted, title: clip(`Release deleted: ${r.name || r.tag_name}`, 250), url: repo.html_url,
    author: { name: s.login, url: s.html_url, icon_url: s.avatar_url }, thumbnail: s.avatar_url ? { url: s.avatar_url } : undefined,
    fields: [{ name: 'Tag', value: code(clip(r.tag_name, 80)), inline: true }, { name: 'Deleted by', value: link(s.login, s.html_url), inline: true }],
    footer: { text: repo.full_name }, timestamp: new Date().toISOString(),
  }]);
}

async function dispatchMessage(p) {
  const repo = p.repository || { full_name: env.GITHUB_REPOSITORY || 'repository', html_url: '' };
  const tag = (env.TEST_TAG || '').trim();
  if (tag) {
    const rel = await ghJson(`/repos/${repo.full_name}/releases/${tag === 'latest' ? 'latest' : `tags/${encodeURIComponent(tag)}`}`);
    if (!rel) throw new Error(`Release "${tag}" was not found in ${repo.full_name}`);
    return releaseMessage({ ...p, repository: repo, release: rel }, 'test');
  }
  const s = p.sender || {};
  return wrap(`✅ Test notification from **${repo.full_name}**`, [{
    color: COLORS.test, title: 'The release webhook is working',
    description: 'New releases and release updates will be posted here. Run this workflow with a tag (or "latest") to preview how a real release looks.',
    author: { name: s.login || 'GitHub Actions', icon_url: s.avatar_url }, footer: { text: repo.full_name }, timestamp: new Date().toISOString(),
  }]);
}

// ------------------------------------------------------------------ main
export async function build(name, p) {
  if (name === 'workflow_dispatch') return dispatchMessage(p);
  if (name !== 'release') return null;
  switch (p.action) {
    case 'published': return releaseMessage(p, 'published');
    case 'edited': return releaseMessage(p, 'edited');
    case 'deleted': return p.release?.draft ? null : deletedMessage(p);
    default: return null;
  }
}

async function main() {
  const name = env.GITHUB_EVENT_NAME || '';
  const path = env.GITHUB_EVENT_PATH;
  if (!path) { console.error('GITHUB_EVENT_PATH is not set (this script is meant to run inside GitHub Actions)'); process.exit(1); }
  if (!env.DRY_RUN && !(env.DISCORD_WEBHOOK_URL || '').trim()) {
    console.log('::warning::DISCORD_WEBHOOK_URL is empty (secret missing): nothing was sent.');
    return;
  }
  if (!env.DRY_RUN && !env.ALLOW_ANY_WEBHOOK_URL && !/^https:\/\/(?:[a-z]+\.)?(?:discord|discordapp)\.com\/api\/webhooks\//i.test(env.DISCORD_WEBHOOK_URL.trim())) {
    console.log('::error::DISCORD_WEBHOOK_URL does not look like a Discord webhook URL (https://discord.com/api/webhooks/...).');
    process.exit(1);
  }
  const payload = JSON.parse(readFileSync(path, 'utf8'));
  const msg = await build(name, payload);
  if (!msg) { console.log(`Nothing to report for event "${name}" / action "${payload.action ?? '-'}".`); return; }
  const t = total(msg.embeds);
  if (t > 6000) console.log(`::warning::message is ${t} characters, Discord may reject it`);
  await send(msg);
  console.log(`Sent ${msg.embeds.length} embed(s) to Discord for "${name}${payload.action ? '/' + payload.action : ''}".`);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((e) => { console.log(`::error::${e.message}`); process.exit(1); });
}
