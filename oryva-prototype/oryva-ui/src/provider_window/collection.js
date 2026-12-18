// Read the rendered list inside the owner's existing WebView, never session data.
(() => {
    if (location.origin !== 'https://open.spotify.com') return null;
    const main = document.querySelector('main');
    const list = main?.querySelector('[data-testid="playlist-tracklist"], [data-testid="track-list"], [role="grid"]');
    if (!list) return null;
    const rows = [];
    for (const row of list.querySelectorAll('[data-testid="tracklist-row"]')) {
        const index = Number(row.closest('[aria-rowindex]')?.getAttribute('aria-rowindex'));
        const name = row.querySelector('a[href*="/track/"], [data-testid="internal-track-link"]')?.textContent.trim();
        const artist = [...row.querySelectorAll('a[href*="/artist/"]')].map(a => a.textContent.trim()).join(', ');
        if (index && name && artist) rows.push([index, name, artist]);
    }
    let scroll = list;
    while (scroll && !(scroll.scrollHeight > scroll.clientHeight && /auto|scroll/.test(getComputedStyle(scroll).overflowY)))
        scroll = scroll.parentElement;
    scroll ||= document.scrollingElement;
    const bottom = scroll.scrollHeight - scroll.clientHeight - scroll.scrollTop < 3;
    if (rows.length && !bottom) scroll.scrollTop += Math.max(50, scroll.clientHeight * 0.65);
    return {
        path: location.pathname, title: main.querySelector('h1')?.textContent.trim() || '',
        rows, bottom, count: Math.max(0, Number(list.getAttribute('aria-rowcount')) || 0)
    };
})()
