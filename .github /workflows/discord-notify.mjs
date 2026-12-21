#!/usr/bin/env node
// GitHub activity -> Discord webhook. Everything shown in Discord is in English.
// Zero dependencies (Node 18+). Runs inside GitHub Actions, see .github/workflows/discord-notify.yml
//
// Environment:
//   DISCORD_WEBHOOK_URL   required (repository secret)
//   GITHUB_TOKEN          optional, lets the script read per-file +/- line counts from the GitHub API
//   DRY_RUN=1             print the Discord payload instead of sending it (for local tests)
//   ALLOW_ANY_WEBHOOK_URL=1  skip the "looks like a Discord URL" check (local tests against a mock server)
//   MAX_COMMITS           commits shown in detail per push (default 4)
//   MAX_FILES             files listed per commit (default 12)
//   GITHUB_API_URL        default https://api.github.com
import { readFileSync } from 'node:fs';

const env = process.env;
const API = (env.GITHUB_API_URL || 'https://api.github.com').replace(/\/$/, '');
const num = (v, d) => { const n = parseInt(v, 10); return Number.isFinite(n) && n > 0 ? n : d; };
const MAX_COMMITS = num(env.MAX_COMMITS, 4);
const MAX_FILES = num(env.MAX_FILES, 12);
const EMBED_BUDGET = 5800;   // Discord allows 6000 characters over all embeds of one message

const COLORS = { push: 0x2f81f7, force: 0xf0883e, create: 0x3fb950, delete: 0xf85149, open: 0x3fb950, merged: 0x8957e5, closed: 0xf85149, release: 0xd29922, test: 0x768390 };
const WEB_UPLOAD = /^(add|update|delete|rename) .*\bvia upload\b/i;

// ------------------------------------------------------------------ small helpers
export const clip = (s, n) => { s = String(s ?? ''); return s.length <= n ? s : s.slice(0, Math.max(0, n - 1)).trimEnd() + '…'; };
const short = (sha) => String(sha || '').slice(0, 7);
const plural = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`;
const link = (text, url) => (url ? `[${text}](${url})` : text);
const code = (s) => '`' + String(s).replace(/`/g, "'") + '`';
const branchUrl = (repo, b) => `${repo.html_url}/tree/${b.split('/').map(encodeURIComponent).join('/')}`;
const avatarOf = (login, fallbackName) => login ? `https://github.com/${encodeURIComponent(login)}.png?size=128` : `https://github.com/identicons/${encodeURIComponent(fallbackName || 'unknown')}.png`;
const splitMessage = (m) => { const t = String(m || '').replace(/\r\n/g, '\n').trim(); const i = t.indexOf('\n'); return i < 0 ? [t, ''] : [t.slice(0, i).trim(), t.slice(i + 1).trim()]; };

export function embedSize(e) {
  return (e.title || '').length + (e.description || '').length + (e.footer?.text || '').length + (e.author?.name || '').length
    + (e.fields || []).reduce((a, f) => a + f.name.length + f.value.length, 0);
}
const totalSize = (embeds) => embeds.reduce((a, e) => a + embedSize(e), 0);

// ------------------------------------------------------------------ GitHub API (optional detail)
async function ghJson(path) {
  try {
    const headers = { Accept: 'application/vnd.github+json', 'User-Agent': 'discord-notify', 'X-GitHub-Api-Version': '2022-11-28' };
    if (env.GITHUB_TOKEN) headers.Authorization = `Bearer ${env.GITHUB_TOKEN}`;
    const r = await fetch(API + path, { headers });
    if (!r.ok) { console.log(`::notice::GitHub API ${path} answered ${r.status}, using the data from the event instead`); return null; }
    return await r.json();
  } catch (e) { console.log(`::notice::GitHub API unreachable (${e.message}), using the data from the event instead`); return null; }
}

/** files of one commit: [{name, status, add, del, from}] + totals. API first (has line counts), event payload as fallback. */
async function commitFiles(repo, c) {
  const j = await ghJson(`/repos/${repo.full_name}/commits/${c.id}?per_page=100`);
  if (j && Array.isArray(j.files)) {
    return {
      files: j.files.map((f) => ({ name: f.filename, status: f.status, add: f.additions, del: f.deletions, from: f.previous_filename })),
      add: j.stats?.additions ?? null, del: j.stats?.deletions ?? null,
      total: j.files.length >= 100 ? '100+' : j.files.length,
    };
  }
  const files = [
    ...(c.added || []).map((name) => ({ name, status: 'added' })),
    ...(c.modified || []).map((name) => ({ name, status: 'modified' })),
    ...(c.removed || []).map((name) => ({ name, status: 'removed' })),
  ];
  return { files, add: null, del: null, total: files.length };
}

const ICON = { added: '🟢', modified: '🟡', changed: '🟡', removed: '🔴', renamed: '🔵', copied: '🔵' };
function fileLines(d, limit, maxChars = 980) {
  const order = { added: 0, modified: 1, changed: 1, renamed: 2, copied: 2, removed: 3 };
  const sorted = [...d.files].sort((a, b) => (order[a.status] ?? 9) - (order[b.status] ?? 9));
  const out = [];
  let used = 0;
  for (const f of sorted.slice(0, limit)) {
    const nums = f.add != null ? ` +${f.add} −${f.del}` : '';
    const name = f.status === 'renamed' && f.from ? `${f.from} → ${f.name}` : f.name;
    const l = `${ICON[f.status] || '⚪'} ${code(clip(name, 90))}${nums}`;
    if (used + l.length + 1 > maxChars - 30) break;   // never cut a line in half: keep room for the "and N more" line
    out.push(l); used += l.length + 1;
  }
  const more = sorted.length - out.length;
  if (more > 0) out.push(`…and ${plural(more, 'more file')}`);
  return out.join('\n');
}
function fileSummary(d) {
  const n = { added: 0, modified: 0, removed: 0, renamed: 0 };
  for (const f of d.files) { const k = f.status === 'changed' ? 'modified' : f.status === 'copied' ? 'renamed' : f.status; if (k in n) n[k]++; }
  const parts = [];
  if (n.added) parts.push(`${n.added} added`);
  if (n.modified) parts.push(`${n.modified} modified`);
  if (n.renamed) parts.push(`${n.renamed} renamed`);
  if (n.removed) parts.push(`${n.removed} removed`);
  const lines = d.add != null ? ` (+${d.add} −${d.del})` : '';
  return `${plural(d.total === '100+' ? 100 : d.files.length, 'file')} changed${d.total === '100+' ? '+' : ''}${lines}${parts.length ? ' · ' + parts.join(', ') : ''}`;
}

// ------------------------------------------------------------------ Discord delivery
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function send(body) {
  if (env.DRY_RUN) { console.log(JSON.stringify(body, null, 2)); return; }
  const url = (env.DISCORD_WEBHOOK_URL || '').trim();
  for (let attempt = 1; attempt <= 4; attempt++) {
    let r;
    try {
      r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
    } catch (e) {
      if (attempt === 4) throw new Error(`Discord is unreachable: ${e.message}`);
      await sleep(1000 * attempt); continue;
    }
    if (r.ok) return;
    const text = await r.text().catch(() => '');
    if (r.status === 429 && attempt < 4) {
      let wait = 2; try { wait = Number(JSON.parse(text).retry_after) || 2; } catch { /* keep default */ }
      console.log(`::notice::Discord rate limit, waiting ${wait}s`);
      await sleep(Math.min(wait, 30) * 1000 + 100); continue;
    }
    if (r.status >= 500 && attempt < 4) { await sleep(1000 * attempt); continue; }
    throw new Error(`Discord answered ${r.status}: ${clip(text, 300)}`);   // never print the webhook URL
  }
}
const wrap = (content, embeds) => ({
  username: 'GitHub Activity', avatar_url: 'https://github.com/github.png',
  content: clip(content, 300), embeds,
  allowed_mentions: { parse: [] },   // a commit message containing @everyone must never ping anybody
});

// ------------------------------------------------------------------ push
function ctxOf(p) {
  const repo = p.repository;
  const ref = String(p.ref || '');
  const isTag = ref.startsWith('refs/tags/');
  const name = ref.replace(/^refs\/(heads|tags)\//, '');
  const sender = p.sender || {};
  return { repo, ref, isTag, name, sender, pusherLogin: sender.login || p.pusher?.name || 'unknown', pusherUrl: sender.html_url || `https://github.com/${sender.login || ''}` };
}

function commitEmbed(c, x, d, lim, color) {
  const [head, body] = splitMessage(c.message);
  const login = c.author?.username || (c.author?.name === x.sender.login ? x.sender.login : '');
  const web = c.committer?.username === 'web-flow' || WEB_UPLOAD.test(head);
  const uploadedBy = `${link(x.pusherLogin, x.pusherUrl)}${web ? ' — via GitHub web upload / editor' : ' — via git push'}`;
  const e = {
    color,
    author: {
      name: clip(`${c.author?.name || 'Unknown author'}${login && login.toLowerCase() !== (c.author?.name || '').toLowerCase() ? ` (@${login})` : ''}`, 120),
      url: login ? `https://github.com/${login}` : undefined,
      icon_url: avatarOf(login, c.author?.name),   // profile picture of the commit author
    },
    title: clip(head || '(no commit message)', 200),
    url: c.url,
    thumbnail: { url: x.sender.avatar_url || avatarOf(x.sender.login) },   // profile picture of the person who uploaded / pushed
    fields: [
      { name: 'Branch', value: x.isTag ? `Tag ${code(clip(x.name, 80))}` : link(code(clip(x.name, 80)), branchUrl(x.repo, x.name)), inline: true },
      { name: 'Commit', value: link(code(short(c.id)), c.url), inline: true },
      { name: 'Uploaded by', value: clip(uploadedBy, 200), inline: false },
    ],
    footer: { text: clip(`${x.repo.full_name} • ${web ? 'Uploaded via GitHub web' : 'Pushed with git'}`, 100) },
    timestamp: c.timestamp,
  };
  if (body && lim.desc > 0) e.description = clip(body, lim.desc);
  if (d && d.files.length && lim.files > 0) {
    e.fields.push({ name: clip(`Update details — ${fileSummary(d)}`, 250), value: clip(fileLines(d, lim.files), 1000), inline: false });
  } else if (d && d.files.length) {
    e.fields.push({ name: 'Update details', value: clip(fileSummary(d), 250), inline: false });
  }
  return e;
}

async function pushMessage(p) {
  const x = ctxOf(p);
  const { repo } = x;
  const what = x.isTag ? `tag ${x.name}` : `branch ${x.name}`;

  if (p.deleted) {
    return wrap(`🗑️ **${x.pusherLogin}** deleted ${what} in **${repo.full_name}**`, [{
      color: COLORS.delete, title: clip(`${x.isTag ? 'Tag' : 'Branch'} deleted: ${x.name}`, 200), url: repo.html_url,
      author: { name: x.pusherLogin, url: x.pusherUrl, icon_url: x.sender.avatar_url },
      fields: [{ name: x.isTag ? 'Tag' : 'Branch', value: code(clip(x.name, 100)), inline: true }, { name: 'Deleted by', value: link(x.pusherLogin, x.pusherUrl), inline: true }],
      footer: { text: repo.full_name }, timestamp: new Date().toISOString(),
    }]);
  }

  let commits = (p.commits || []).filter((c) => c.distinct !== false);
  if (!commits.length) commits = p.commits || [];
  if (!commits.length && p.head_commit) commits = [p.head_commit];
  const count = commits.length;
  const countText = count >= 20 ? '20+ commits' : plural(count, 'commit');
  const color = p.forced ? COLORS.force : (p.created ? COLORS.create : COLORS.push);

  let lead;
  if (p.created && x.isTag) lead = `🏷️ **${x.pusherLogin}** created tag **${x.name}** in **${repo.full_name}**`;
  else if (p.created) lead = `🌱 **${x.pusherLogin}** created branch **${x.name}** in **${repo.full_name}** (${countText})`;
  else if (p.forced) lead = `⚠️ **${x.pusherLogin}** force-pushed ${countText} to **${x.name}** in **${repo.full_name}**`;
  else lead = `📦 **${x.pusherLogin}** pushed ${countText} to **${x.name}** in **${repo.full_name}**`;

  if (!commits.length) {   // e.g. a branch or tag created at an existing commit that GitHub did not list
    return wrap(lead, [{ color, title: clip(`${x.isTag ? 'Tag' : 'Branch'} ${p.created ? 'created' : 'updated'}: ${x.name}`, 200), url: p.compare || repo.html_url,
      author: { name: x.pusherLogin, url: x.pusherUrl, icon_url: x.sender.avatar_url }, footer: { text: repo.full_name }, timestamp: new Date().toISOString() }]);
  }

  // newest commit first; show the newest MAX_COMMITS in detail
  const shown = commits.slice(-MAX_COMMITS).reverse();
  const details = await Promise.all(shown.map((c) => commitFiles(repo, c)));

  // shrink step by step until the whole message fits into Discord's 6000 character limit
  const plans = [];
  for (const k of [shown.length, 3, 2, 1]) for (const lim of [{ files: MAX_FILES, desc: 600 }, { files: 8, desc: 300 }, { files: 4, desc: 150 }, { files: 0, desc: 0 }]) if (k <= shown.length) plans.push([k, lim]);
  let embeds = [];
  for (const [k, lim] of plans) {
    embeds = shown.slice(0, k).map((c, i) => commitEmbed(c, x, details[i], lim, color));
    const hidden = count - k;
    if (hidden > 0) {
      embeds.push({ color, description: `…and ${plural(hidden, 'more commit')}. ${link('View all changes', p.compare)}`.trim() });
    }
    if (totalSize(embeds) <= EMBED_BUDGET) break;
  }
  return wrap(lead, embeds);
}

// ------------------------------------------------------------------ branch / tag create + delete (separate events)
function refMessage(p, kind) {
  const repo = p.repository, s = p.sender || {};
  const isTag = p.ref_type === 'tag';
  const created = kind === 'create';
  const sub = isTag ? 'Tag' : 'Branch';
  const url = created ? (isTag ? `${repo.html_url}/releases/tag/${encodeURIComponent(p.ref)}` : branchUrl(repo, p.ref)) : repo.html_url;
  return wrap(`${created ? (isTag ? '🏷️' : '🌱') : '🗑️'} **${s.login}** ${created ? 'created' : 'deleted'} ${isTag ? 'tag' : 'branch'} **${p.ref}** in **${repo.full_name}**`, [{
    color: created ? COLORS.create : COLORS.delete, title: clip(`${sub} ${created ? 'created' : 'deleted'}: ${p.ref}`, 200), url,
    author: { name: s.login, url: s.html_url, icon_url: s.avatar_url }, thumbnail: s.avatar_url ? { url: s.avatar_url } : undefined,
    fields: [{ name: sub, value: code(clip(p.ref, 100)), inline: true }, { name: created ? 'Created by' : 'Deleted by', value: link(s.login, s.html_url), inline: true }],
    footer: { text: repo.full_name }, timestamp: new Date().toISOString(),
  }]);
}

// ------------------------------------------------------------------ pull requests
function prMessage(p) {
  const pr = p.pull_request, repo = p.repository, s = p.sender || {};
  const merged = p.action === 'closed' && pr.merged;
  const state = merged ? 'merged' : p.action === 'closed' ? 'closed without merging' : p.action === 'ready_for_review' ? 'marked ready for review' : p.action;
  const color = merged ? COLORS.merged : p.action === 'closed' ? COLORS.closed : COLORS.open;
  const fields = [
    { name: 'Branches', value: `${code(clip(pr.head.ref, 60))} → ${code(clip(pr.base.ref, 60))}`, inline: true },
    { name: pr.draft ? 'Status' : 'Opened by', value: pr.draft ? 'Draft' : link(pr.user.login, pr.user.html_url), inline: true },
    { name: merged ? 'Merged by' : 'Action by', value: link(s.login, s.html_url), inline: true },
    { name: 'Update details', value: `${plural(pr.changed_files ?? 0, 'file')} changed (+${pr.additions ?? 0} −${pr.deletions ?? 0}) · ${plural(pr.commits ?? 0, 'commit')}`, inline: false },
  ];
  if (pr.labels?.length) fields.push({ name: 'Labels', value: clip(pr.labels.map((l) => code(l.name)).join(' '), 300), inline: false });
  const embed = {
    color, title: clip(`Pull request #${pr.number} ${state}: ${pr.title}`, 250), url: pr.html_url,
    author: { name: clip(`${pr.user.login}`, 100), url: pr.user.html_url, icon_url: pr.user.avatar_url },
    thumbnail: s.avatar_url ? { url: s.avatar_url } : undefined,
    fields, footer: { text: repo.full_name }, timestamp: pr.merged_at || pr.closed_at || pr.updated_at || new Date().toISOString(),
  };
  if (pr.body && ['opened', 'reopened', 'ready_for_review'].includes(p.action)) embed.description = clip(pr.body, 700);
  return wrap(`🔀 **${s.login}** ${state} pull request **#${pr.number}** in **${repo.full_name}**`, [embed]);
}

// ------------------------------------------------------------------ releases
function releaseMessage(p) {
  const r = p.release, repo = p.repository, s = p.sender || {};
  return wrap(`🚀 **${s.login}** published release **${r.name || r.tag_name}** in **${repo.full_name}**`, [{
    color: COLORS.release, title: clip(`Release ${r.name || r.tag_name}${r.prerelease ? ' (pre-release)' : ''}`, 250), url: r.html_url,
    author: { name: r.author?.login || s.login, url: r.author?.html_url || s.html_url, icon_url: r.author?.avatar_url || s.avatar_url },
    thumbnail: (r.author?.avatar_url || s.avatar_url) ? { url: r.author?.avatar_url || s.avatar_url } : undefined,
    description: r.body ? clip(r.body, 1500) : undefined,
    fields: [{ name: 'Tag', value: code(clip(r.tag_name, 80)), inline: true }, { name: 'Target', value: code(clip(r.target_commitish || 'default', 80)), inline: true }, { name: 'Published by', value: link(s.login, s.html_url), inline: true }],
    footer: { text: repo.full_name }, timestamp: r.published_at || new Date().toISOString(),
  }]);
}

// ------------------------------------------------------------------ test message (manual run)
function testMessage(p) {
  const repo = p.repository || { full_name: env.GITHUB_REPOSITORY || 'repository', html_url: '' };
  const s = p.sender || {};
  return wrap(`✅ Test notification from **${repo.full_name}**`, [{
    color: COLORS.test, title: 'The Discord webhook is working', description: 'GitHub activity (commits, branches, pull requests, releases) will be posted in this channel.',
    author: { name: s.login || 'GitHub Actions', icon_url: s.avatar_url }, footer: { text: repo.full_name }, timestamp: new Date().toISOString(),
  }]);
}

// ------------------------------------------------------------------ main
export async function build(name, p) {
  switch (name) {
    case 'push': return pushMessage(p);
    case 'create': return refMessage(p, 'create');
    case 'delete': return refMessage(p, 'delete');
    case 'pull_request': case 'pull_request_target':
      return ['opened', 'reopened', 'closed', 'ready_for_review'].includes(p.action) ? prMessage(p) : null;
    case 'release': return p.action === 'published' ? releaseMessage(p) : null;
    case 'workflow_dispatch': return testMessage(p);
    default: return null;
  }
}

async function main() {
  const name = env.GITHUB_EVENT_NAME || '';
  const path = env.GITHUB_EVENT_PATH;
  if (!path) { console.error('GITHUB_EVENT_PATH is not set (this script is meant to run inside GitHub Actions)'); process.exit(1); }
  if (!env.DRY_RUN && !(env.DISCORD_WEBHOOK_URL || '').trim()) {
    console.log('::warning::DISCORD_WEBHOOK_URL is empty (secret missing, or this run comes from a fork): nothing was sent.');
    return;
  }
  if (!env.DRY_RUN && !env.ALLOW_ANY_WEBHOOK_URL && !/^https:\/\/(?:[a-z]+\.)?(?:discord|discordapp)\.com\/api\/webhooks\//i.test(env.DISCORD_WEBHOOK_URL.trim())) {
    console.log('::error::DISCORD_WEBHOOK_URL does not look like a Discord webhook URL (https://discord.com/api/webhooks/...).');
    process.exit(1);
  }
  const payload = JSON.parse(readFileSync(path, 'utf8'));
  const msg = await build(name, payload);
  if (!msg) { console.log(`Nothing to report for event "${name}" / action "${payload.action ?? '-'}".`); return; }
  const size = totalSize(msg.embeds);
  if (size > 6000) console.log(`::warning::message is ${size} characters, Discord may reject it`);
  await send(msg);
  console.log(`Sent ${msg.embeds.length} embed(s) to Discord for "${name}".`);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((e) => { console.log(`::error::${e.message}`); process.exit(1); });
}
