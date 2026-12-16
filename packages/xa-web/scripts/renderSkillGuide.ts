/**
 * Zero-dependency Markdown -> standalone HTML renderer for `docs/SKILL_DEV_GUIDE.md`.
 * Generates `dist/skill-dev-guide/index.html` (Light/Dark theme, card sections, GFM tables,
 * offline syntax highlighting, copy buttons) so Markdown remains the single source of truth.
 */

function escHtml(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
}

function renderInline(raw: string): string {
  // 1. Extract inline code spans first so inner markdown characters are preserved literally
  const tokens: string[] = []
  let text = raw.replace(/`([^`]+)`/g, (_m, code: string) => {
    const idx = tokens.length
    tokens.push(`<code>${escHtml(code)}</code>`)
    return `\u0000CODE${idx}\u0000`
  })
  text = escHtml(text)
  // 2. Links: [label](url)
  text = text.replace(
    /\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g,
    '<a href="$2" target="_blank" rel="noopener noreferrer">$1</a>',
  )
  // 3. Bold: **text**
  text = text.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>')
  // 4. Restore inline code spans
  text = text.replace(/\u0000CODE(\d+)\u0000/g, (_m, idx: string) => tokens[Number(idx)] ?? '')
  return text
}

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, '').replace(/\|$/, '')
  const cells: string[] = []
  let cur = ''
  for (let i = 0; i < trimmed.length; i++) {
    if (trimmed[i] === '\\' && trimmed[i + 1] === '|') {
      cur += '|'
      i++
    } else if (trimmed[i] === '|') {
      cells.push(cur.trim())
      cur = ''
    } else {
      cur += trimmed[i]
    }
  }
  cells.push(cur.trim())
  return cells
}

function isTableSeparator(line: string): boolean {
  const t = line.trim()
  return /^\|?[\s:-]+\|[\s|:-]*$/.test(t) && t.includes('-')
}

function renderMarkdownBlocks(lines: string[]): string {
  const out: string[] = []
  let i = 0

  while (i < lines.length) {
    const line = lines[i]
    const trimmed = line.trim()

    if (!trimmed) {
      i++
      continue
    }

    // Fenced code block
    const fenceMatch = trimmed.match(/^```([a-zA-Z0-9_-]*)\s*$/)
    if (fenceMatch) {
      const lang = fenceMatch[1].toLowerCase()
      const codeLines: string[] = []
      i++
      while (i < lines.length && !lines[i].trim().startsWith('```')) {
        codeLines.push(lines[i])
        i++
      }
      if (i < lines.length) i++ // consume closing fence
      const cls = lang && lang !== 'text' ? ` class="lang-${escHtml(lang)}"` : ''
      out.push(`<pre><code${cls}>${escHtml(codeLines.join('\n'))}</code></pre>`)
      continue
    }

    // Headings h3 / h4
    const h4 = trimmed.match(/^####\s+(.+)$/)
    if (h4) {
      out.push(`<h4>${renderInline(h4[1])}</h4>`)
      i++
      continue
    }
    const h3 = trimmed.match(/^###\s+(.+)$/)
    if (h3) {
      out.push(`<h3>${renderInline(h3[1])}</h3>`)
      i++
      continue
    }

    // Blockquote -> styled .tip callout
    if (trimmed.startsWith('>')) {
      const qLines: string[] = []
      while (i < lines.length && lines[i].trim().startsWith('>')) {
        qLines.push(lines[i].trim().replace(/^>\s?/, ''))
        i++
      }
      out.push(`<div class="tip">${renderInline(qLines.join(' '))}</div>`)
      continue
    }

    // GFM Table
    if (
      trimmed.includes('|') &&
      i + 1 < lines.length &&
      isTableSeparator(lines[i + 1])
    ) {
      const headers = splitTableRow(lines[i])
      i += 2
      const rows: string[][] = []
      while (i < lines.length && lines[i].trim().includes('|') && !lines[i].trim().startsWith('#')) {
        rows.push(splitTableRow(lines[i]))
        i++
      }
      const thead = `<thead><tr>${headers.map((h) => `<th>${renderInline(h)}</th>`).join('')}</tr></thead>`
      const tbody = `<tbody>${rows
        .map((r) => `<tr>${r.map((c) => `<td>${renderInline(c)}</td>`).join('')}</tr>`)
        .join('')}</tbody>`
      out.push(`<table>${thead}${tbody}</table>`)
      continue
    }

    // Unordered list (supports 1 level of nested `-` items)
    if (/^[-*]\s+/.test(trimmed)) {
      const items: string[] = []
      while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
        const curLine = lines[i]
        const content = curLine.replace(/^\s*[-*]\s+/, '')
        i++
        const subItems: string[] = []
        while (i < lines.length && /^\s{2,}[-*]\s+/.test(lines[i])) {
          subItems.push(`<li>${renderInline(lines[i].replace(/^\s*[-*]\s+/, ''))}</li>`)
          i++
        }
        const nested = subItems.length ? `<ul>${subItems.join('')}</ul>` : ''
        items.push(`<li>${renderInline(content)}${nested}</li>`)
      }
      out.push(`<ul>${items.join('')}</ul>`)
      continue
    }

    // Ordered list (supports nested `-` sub-items)
    if (/^\d+\.\s+/.test(trimmed)) {
      const items: string[] = []
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        const content = lines[i].replace(/^\s*\d+\.\s+/, '')
        i++
        const subItems: string[] = []
        while (i < lines.length && /^\s{2,}[-*]\s+/.test(lines[i])) {
          subItems.push(`<li>${renderInline(lines[i].replace(/^\s*[-*]\s+/, ''))}</li>`)
          i++
        }
        const nested = subItems.length ? `<ul>${subItems.join('')}</ul>` : ''
        items.push(`<li>${renderInline(content)}${nested}</li>`)
      }
      out.push(`<ol>${items.join('')}</ol>`)
      continue
    }

    // Paragraph (join consecutive plain lines)
    const pLines: string[] = []
    while (
      i < lines.length &&
      lines[i].trim() !== '' &&
      !/^(#{2,4}\s+|```|>|[-*]\s+|\d+\.\s+)/.test(lines[i].trim()) &&
      !(lines[i].trim().includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
    ) {
      pLines.push(lines[i].trim())
      i++
    }
    if (pLines.length) {
      out.push(`<p>${renderInline(pLines.join(' '))}</p>`)
    }
  }

  return out.join('\n')
}

export function renderSkillGuideHtml(markdown: string): string {
  const lines = markdown.replace(/\r\n/g, '\n').split('\n')

  let title = 'xa-buddy 自定义技能开发指南'
  const introLines: string[] = []
  const sections: Array<{ heading: string; lines: string[] }> = []

  let i = 0
  while (i < lines.length) {
    const trimmed = lines[i].trim()
    if (trimmed.startsWith('# ') && sections.length === 0 && introLines.length === 0) {
      title = trimmed.slice(2).trim()
      i++
      continue
    }
    if (trimmed.startsWith('## ')) {
      sections.push({ heading: trimmed.slice(3).trim(), lines: [] })
      i++
      continue
    }
    if (sections.length === 0) {
      if (trimmed) introLines.push(trimmed)
    } else {
      sections[sections.length - 1].lines.push(lines[i])
    }
    i++
  }

  const subtitleHtml = introLines.length
    ? `<p>${renderInline(introLines.join(' '))}</p>`
    : ''

  const sectionsHtml = sections
    .map((sec, idx) => {
      const body = renderMarkdownBlocks(sec.lines)
      return `      <section id="sec-${idx + 1}">
        <h2>${renderInline(sec.heading)}</h2>
${body}
      </section>`
    })
    .join('\n\n')

  return `<!doctype html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <link rel="icon" type="image/svg+xml" href="../favicon.svg" />
    <title>${escHtml(title)}</title>
    <script>
      (function () {
        var saved = localStorage.getItem('xa-theme') || 'system';
        var dark = saved === 'dark' || (saved === 'system' && window.matchMedia('(prefers-color-scheme: dark)').matches);
        document.documentElement.dataset.theme = dark ? 'dark' : 'light';
      })();
    </script>
    <style>
      :root {
        --bg: #f5f6f7;
        --card: #ffffff;
        --card-subtle: #f8fafc;
        --border: #d9e3ec;
        --text: #30343b;
        --text-strong: #252f39;
        --muted: #657381;
        --accent: #057feb;
        --accent-soft: #edf5ff;
        --accent-border: #b8d7ff;
        --accent-text: #0b426f;
        --inline-code-bg: #eceef0;
        --inline-code-text: #252f39;
        --code-bg: #171c21;
        --code-text: #e2e8f0;
        --code-border: #262e36;
      }
      html[data-theme="dark"] {
        color-scheme: dark;
        --bg: #111519;
        --card: #1b2127;
        --card-subtle: #20272e;
        --border: #2b343d;
        --text: #e2e8f0;
        --text-strong: #f8fafc;
        --muted: #94a3b8;
        --accent: #3686e6;
        --accent-soft: rgba(5, 127, 235, 0.14);
        --accent-border: rgba(54, 134, 230, 0.35);
        --accent-text: #b8d7ff;
        --inline-code-bg: #262e36;
        --inline-code-text: #e2e8f0;
        --code-bg: #0d1115;
        --code-text: #e2e8f0;
        --code-border: #262e36;
      }
      * { box-sizing: border-box; }
      body {
        margin: 0;
        font-family: Verdana, Arial, "Microsoft YaHei", "PingFang SC", sans-serif;
        font-size: 13.5px;
        background: var(--bg);
        color: var(--text);
        line-height: 1.75;
        -webkit-font-smoothing: antialiased;
      }
      a { color: var(--accent); text-decoration: none; }
      a:hover { text-decoration: underline; }
      .wrap {
        width: 100%;
        max-width: 1180px;
        margin: 0 auto;
        padding: 36px clamp(20px, 4vw, 48px) 84px;
      }
      header {
        padding: 0 0 22px;
        margin-bottom: 24px;
        border-bottom: 1px solid var(--border);
      }
      .header-row {
        display: flex;
        align-items: center;
        justify-content: space-between;
        gap: 12px;
        margin-bottom: 8px;
      }
      .brand { display: flex; align-items: center; gap: 10px; }
      .brand img { width: 24px; height: 24px; display: block; }
      header h1 { margin: 0; font-size: 20px; font-weight: 600; color: var(--text-strong); line-height: 1.3; }
      header p { margin: 0; color: var(--muted); font-size: 13px; }
      .theme-btn {
        height: 30px;
        padding: 0 10px;
        border-radius: 6px;
        border: 1px solid var(--border);
        background: var(--card);
        color: var(--text);
        font-size: 12px;
        font-family: inherit;
        cursor: pointer;
        flex-shrink: 0;
      }
      .theme-btn:hover { border-color: var(--accent); color: var(--accent); }
      section {
        background: var(--card);
        border: 1px solid var(--border);
        border-radius: 8px;
        padding: 24px 28px;
        margin-bottom: 20px;
      }
      h2 { margin: 0 0 12px; font-size: 15px; font-weight: 600; color: var(--text-strong); }
      h3 { margin: 16px 0 8px; font-size: 13px; font-weight: 600; color: var(--text-strong); }
      h4 { margin: 14px 0 6px; font-size: 12.5px; font-weight: 600; color: var(--text-strong); }
      p, li { font-size: 13px; color: var(--muted); }
      ul, ol { padding-left: 20px; margin: 8px 0; }
      li { margin-bottom: 6px; }
      strong { color: var(--text-strong); }
      code {
        font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
        font-size: 12px;
        background: var(--inline-code-bg);
        color: var(--inline-code-text);
        padding: 1px 5px;
        border-radius: 4px;
      }
      pre {
        position: relative;
        background: var(--code-bg);
        color: var(--code-text);
        border: 1px solid var(--code-border);
        padding: 14px 16px;
        border-radius: 6px;
        overflow-x: auto;
        font-size: 12px;
        line-height: 1.6;
        margin: 8px 0 12px;
      }
      pre code { background: transparent; color: inherit; padding: 0; }
      .code-copy {
        position: absolute;
        top: 8px;
        right: 8px;
        height: 24px;
        padding: 0 8px;
        border-radius: 4px;
        border: 1px solid rgba(148, 163, 184, 0.35);
        background: rgba(15, 23, 42, 0.72);
        color: #cbd5e1;
        font-size: 11px;
        font-family: inherit;
        cursor: pointer;
        opacity: 0.75;
      }
      .code-copy:hover { opacity: 1; border-color: #38bdf8; color: #fff; }
      table { width: 100%; border-collapse: collapse; font-size: 12.5px; margin: 8px 0 12px; }
      th, td { text-align: left; padding: 9px 12px; border-bottom: 1px solid var(--border); }
      th { background: var(--card-subtle); color: var(--text-strong); font-weight: 600; }
      td { color: var(--muted); }
      .tip {
        background: var(--accent-soft);
        border: 1px solid var(--accent-border);
        border-left: 3px solid var(--accent);
        padding: 10px 14px;
        border-radius: 6px;
        font-size: 12.5px;
        color: var(--accent-text);
        margin: 12px 0 6px;
      }
      .tip strong { color: var(--accent-text); }
      .hl-kw  { color: #7dd3fc; }
      .hl-ty  { color: #fcd34d; }
      .hl-str { color: #86efac; }
      .hl-num { color: #f9a8d4; }
      .hl-cmt { color: #64748b; font-style: italic; }
      .hl-key { color: #93c5fd; }
      .hl-sec { color: #c4b5fd; font-weight: 600; }
      .hl-pre { color: #f472b6; }
    </style>
  </head>
  <body>
    <div class="wrap">
      <header>
        <div class="header-row">
          <div class="brand">
            <img src="../favicon.svg" alt="" />
            <h1>${escHtml(title)}</h1>
          </div>
          <button type="button" class="theme-btn" id="themeToggle">切换主题</button>
        </div>
        ${subtitleHtml}
      </header>

${sectionsHtml}
    </div>

    <script>
      (function () {
        var btn = document.getElementById('themeToggle');
        function syncLabel() {
          var isDark = document.documentElement.dataset.theme === 'dark';
          btn.textContent = isDark ? '☀ 浅色模式' : '🌙 暗色模式';
        }
        syncLabel();
        btn.addEventListener('click', function () {
          var next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
          document.documentElement.dataset.theme = next;
          localStorage.setItem('xa-theme', next);
          syncLabel();
        });

        // Add copy button to every code block
        document.querySelectorAll('pre').forEach(function (pre) {
          var codeEl = pre.querySelector('code');
          if (!codeEl) return;
          var copy = document.createElement('button');
          copy.type = 'button';
          copy.className = 'code-copy';
          copy.textContent = '复制';
          copy.addEventListener('click', function () {
            if (navigator.clipboard && navigator.clipboard.writeText) {
              navigator.clipboard.writeText(codeEl.textContent || '').then(function () {
                copy.textContent = '已复制 ✓';
                setTimeout(function () { copy.textContent = '复制'; }, 1600);
              });
            }
          });
          pre.appendChild(copy);
        });

        function escHtml(s) {
          return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
        }
        function highlight(code, lang) {
          var rules = {
            rust: [
              ['cmt', /\\/\\/[^\\n]*/],
              ['pre', /#\\[[^\\]]+\\]/],
              ['str', /"(?:\\\\.|[^"\\\\])*"/],
              ['kw',  /\\b(?:use|struct|async|fn|let|if|else|return|await|true|false|pub|mut|match)\\b/],
              ['ty',  /\\b(?:String|Result|Option|Some|None|Ok|Err|Json|Value|State|HeaderMap|StatusCode|Router|VoiceReq|VoiceResp|SkillContext|MediaEventRequest|MediaEventKind|CoreMediaPlayRequest)\\b/],
              ['num', /\\b\\d+\\b/]
            ],
            go: [
              ['cmt', /\\/\\/[^\\n]*/],
              ['str', /\`[^\`]*\`|"(?:\\\\.|[^"\\\\])*"/],
              ['kw',  /\\b(?:package|import|type|struct|func|if|return|var|map|any|true|false|nil)\\b/],
              ['ty',  /\\b(?:string|bool|int|error|voiceReq)\\b/],
              ['num', /\\b\\d+\\b/]
            ],
            python: [
              ['cmt', /#[^\\n]*/],
              ['str', /f?"(?:\\\\.|[^"\\\\])*"|f?'(?:\\\\.|[^'\\\\])*'/],
              ['kw',  /\\b(?:import|from|class|def|if|elif|else|return|for|in|as|with|True|False|None|and|or|not)\\b/],
              ['ty',  /\\b(?:int|str|dict|list|bool|BaseHTTPRequestHandler|ThreadingHTTPServer)\\b/],
              ['num', /\\b\\d+\\b/]
            ],
            toml: [
              ['cmt', /#[^\\n]*/],
              ['sec', /^\\s*\\[[^\\]]+\\]/m],
              ['str', /"(?:\\\\.|[^"\\\\])*"/],
              ['key', /^[a-zA-Z0-9_-]+(?=\\s*=)/m],
              ['num', /\\b\\d+\\b/]
            ],
            json: [
              ['cmt', /\\/\\/[^\\n]*/],
              ['key', /"(?:\\\\.|[^"\\\\])*"(?=\\s*:)/],
              ['str', /"(?:\\\\.|[^"\\\\])*"/],
              ['kw',  /\\b(?:true|false|null)\\b/],
              ['num', /\\b\\d+\\b/]
            ],
            bash: [
              ['cmt', /#[^\\n]*/],
              ['str', /"(?:\\\\.|[^"\\\\])*"|'[^']*'/],
              ['kw',  /\\b(?:cargo|rustup|go|python3|uv|chmod|docker|cd|cp|zip|curl|xa-server|exec)\\b/]
            ],
            html: [
              ['cmt', /<!--[\\s\\S]*?-->|\\/\\/[^\\n]*/],
              ['str', /"(?:\\\\.|[^"\\\\])*"|'[^']*'/],
              ['kw',  /<\\/?[a-zA-Z0-9-]+|\\/?\\>/],
              ['key', /\\b(?:lang|charset|name|content|rel|href|src|class|onclick|data-theme)(?==)/]
            ]
          };
          var list = rules[lang];
          if (!list) return escHtml(code);
          var combined = new RegExp(list.map(function (r) { return '(' + r[1].source + ')'; }).join('|'), 'gm');
          var out = '';
          var last = 0;
          var m;
          while ((m = combined.exec(code)) !== null) {
            if (m.index > last) out += escHtml(code.slice(last, m.index));
            var cls = '';
            for (var i = 0; i < list.length; i++) {
              if (m[i + 1] !== undefined) { cls = list[i][0]; break; }
            }
            out += '<span class="hl-' + cls + '">' + escHtml(m[0]) + '</span>';
            last = combined.lastIndex;
          }
          if (last < code.length) out += escHtml(code.slice(last));
          return out;
        }
        document.querySelectorAll('pre code[class^="lang-"]').forEach(function (el) {
          var lang = el.className.replace('lang-', '').trim();
          el.innerHTML = highlight(el.textContent || '', lang);
        });
      })();
    </script>
  </body>
</html>
`
}
