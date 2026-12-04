(root, {prompt = false, bullet = '-', paragraph = '\n\n', strong = '**', emphasis = '*'} = {}) => {
  const chrome = '.sr-only, [hidden], [aria-hidden="true"], [data-code-block-controls], svg, button';
  const block = 'address, article, blockquote, div, h1, h2, h3, h4, h5, h6, li, ol, p, pre, section, table, ul, hr';
  const fence = text => '`'.repeat(Math.max(0, ...(text.match(/`+/g) || []).map(t => t.length)) + 1);
  const render = parent => {
    let output = '', boundary = false;
    for (const child of parent.childNodes) {
      const part = node(child);
      if (!part) continue;
      const isBlock = child.nodeType === Node.ELEMENT_NODE && child.matches(block);
      if ((boundary || isBlock) && output.trim() && part.trim())
        output = output.trimEnd() + paragraph;
      output += part;
      if (part.trim()) boundary = isBlock;
    }
    return output;
  };
  const node = child => {
    if (child.nodeType === Node.TEXT_NODE) {
      // Source formatting often places whitespace-only nodes between block siblings.
      if (child.previousElementSibling?.matches(block) || child.nextElementSibling?.matches(block))
        return child.textContent.trim() ? child.textContent : '';
      return child.textContent;
    }
    if (child.nodeType !== Node.ELEMENT_NODE || child.matches(chrome) ||
        (child.checkVisibility && !child.checkVisibility({visibilityProperty: true, opacityProperty: true}) &&
          getComputedStyle(child).display !== 'contents')) return '';
    const tag = child.tagName;
    if (tag === 'BR') return '\n';
    if (tag === 'HR') return '---';
    if (tag === 'PRE') {
      const code = child.querySelector('code') || child;
      const text = code.textContent.replace(/\n$/, '');
      const marker = fence(text).padEnd(3, '`');
      const lang = [...code.classList].find(s => /^language-[\w+-]+$/.test(s))?.slice(9) || '';
      return marker + lang + '\n' + text + '\n' + marker;
    }
    if (tag === 'TABLE') {
      const rows = [...child.rows].map(row => [...row.cells].map(cell =>
        render(cell).trim().replace(/\|/g, '\\|').replace(/\n+/g, '<br>')));
      if (!rows.length) return '';
      rows.splice(1, 0, rows[0].map(() => '---'));
      return rows.map(row => '| ' + row.join(' | ') + ' |').join('\n');
    }
    if (tag === 'OL' || tag === 'UL') {
      let index = child.start || 1;
      return [...child.children].filter(e => e.tagName === 'LI').map(e => {
        const marker = tag === 'OL' ? (index++) + '.' : bullet;
        const indent = ' '.repeat(marker.length + 1);
        return marker + ' ' + render(e).trim().replace(/\n(?!\n)/g, '\n' + indent);
      }).join('\n');
    }
    const text = render(child);
    if (!text) return '';
    if (/^H[1-6]$/.test(tag)) return '#'.repeat(Number(tag[1])) + ' ' + text.trim();
    if (tag === 'BLOCKQUOTE') return text.split('\n').map(line => '> ' + line).join('\n');
    if (tag === 'STRONG' || tag === 'B') return strong + text + strong;
    if (tag === 'EM' || tag === 'I') return emphasis + text + emphasis;
    if (tag === 'DEL' || tag === 'S') return '~~' + text + '~~';
    if (tag === 'CODE') {
      const marker = fence(text);
      const pad = text.startsWith('`') || text.endsWith('`') || (/^ .* $/.test(text) && /\S/.test(text)) ? ' ' : '';
      return marker + pad + text + pad + marker;
    }
    if (tag === 'A' && child.hasAttribute('href')) {
      const href = child.getAttribute('href');
      if (prompt && (text === href || text === child.href)) return text;
      if (!/^\s*(?:javascript|data|vbscript):/i.test(href)) return '[' + text + '](' + href + ')';
    }
    return text;
  };
  return render(root).replace(/\n+$/, '');
}
