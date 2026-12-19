// Fetches and displays plugin marketplace entries from TOML feeds.
(function () {
  function parseTomlEntries(text) {
    const entries = [];
    const lines = text.split('\n');
    let inEntry = false;
    let current = {};

    for (const line of lines) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith('#')) continue;

      if (trimmed === '[[entries]]') {
        if (inEntry && Object.keys(current).length > 0) {
          entries.push(current);
        }
        current = {};
        inEntry = true;
        continue;
      }

      if (!inEntry) continue;

      // A value is a basic string, whose escapes JSON shares, or a literal 'string'.
      const match = trimmed.match(/^(\w+)\s*=\s*(?:("(?:[^"\\]|\\.)*")|'([^']*)')$/);
      if (match) {
        current[match[1]] = match[2] ? JSON.parse(match[2]) : match[3];
      }
    }

    if (inEntry && Object.keys(current).length > 0) {
      entries.push(current);
    }

    return entries;
  }

  function renderEntries(sectionId, entries) {
    const section = document.getElementById(sectionId);
    if (!section) return;

    const empty = section.querySelector('.empty');
    const table = section.querySelector('.plugin-table');
    const tbody = table.querySelector('tbody');
    const error = section.querySelector('.error');

    if (entries.length === 0) {
      empty.hidden = false;
      table.hidden = true;
      error.hidden = true;
      return;
    }

    empty.hidden = true;
    table.hidden = false;
    error.hidden = true;

    tbody.replaceChildren();
    for (const entry of entries) {
      const row = document.createElement('tr');

      const idCell = document.createElement('td');
      idCell.textContent = entry.id || '';
      row.appendChild(idCell);

      const nameCell = document.createElement('td');
      nameCell.textContent = entry.name || '';
      row.appendChild(nameCell);

      const versionCell = document.createElement('td');
      versionCell.textContent = entry.version || '';
      row.appendChild(versionCell);

      const sourceCell = document.createElement('td');
      const source = entry.source || '';
      if (source.startsWith('https://')) {
        const link = document.createElement('a');
        link.href = source;
        link.textContent = source;
        link.rel = 'noopener noreferrer';
        sourceCell.appendChild(link);
      } else {
        sourceCell.textContent = source;
      }
      row.appendChild(sourceCell);

      const hashCell = document.createElement('td');
      hashCell.textContent = entry.module_sha256 || '';
      hashCell.style.fontFamily = 'ui-monospace, monospace';
      hashCell.style.fontSize = '0.8125rem';
      row.appendChild(hashCell);

      tbody.appendChild(row);
    }
  }

  function showError(sectionId) {
    const section = document.getElementById(sectionId);
    if (!section) return;
    const empty = section.querySelector('.empty');
    const table = section.querySelector('.plugin-table');
    const error = section.querySelector('.error');
    empty.hidden = true;
    table.hidden = true;
    error.hidden = false;
  }

  async function loadFeed(sectionId, url) {
    try {
      const response = await fetch(url, { cache: 'no-store' });
      if (!response.ok) throw new Error('HTTP ' + response.status);
      const text = await response.text();
      const entries = parseTomlEntries(text);
      renderEntries(sectionId, entries);
    } catch (e) {
      showError(sectionId);
    }
  }

  document.addEventListener('DOMContentLoaded', function () {
    loadFeed('verified', '/plugins/verified.toml');
    loadFeed('community', '/plugins/community.toml');
  });
})();
