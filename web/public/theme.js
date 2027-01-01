// Apply the saved palette before the app or its styles paint.
(() => {
  const media = window.matchMedia('(prefers-color-scheme: dark)');
  const palettes = {
    ocean: ['#eef1f3', '#101b23'],
    pink: ['#fff3f9', '#271020'],
    pixel: ['#f5f2ff', '#17152e'],
    fire: ['#fff5ee', '#241511'],
    basic: ['#ffffff', '#101010'],
    jade: ['#f3f8f1', '#10241e'],
  };
  function apply() {
    let design = 'ocean';
    let preference = 'system';
    try {
      const preset = localStorage.getItem('octipus-design');
      if (Object.hasOwn(palettes, preset)) design = preset;
      const saved = localStorage.getItem('octipus-theme');
      if (['light', 'dark', 'system'].includes(saved)) preference = saved;
    } catch (error) { console.warn('Could not read appearance preference', error); }
    const dark = preference === 'dark' || (preference === 'system' && media.matches);
    document.documentElement.classList.toggle('dark', dark);
    document.documentElement.dataset.design = design;
    document.documentElement.dataset.themePreference = preference;
    document.documentElement.style.colorScheme = dark ? 'dark' : 'light';
    document.querySelector('meta[name="theme-color"]')?.setAttribute('content', palettes[design][dark ? 1 : 0]);
    window.dispatchEvent(new Event('octipus-theme-applied'));
  }
  media.addEventListener('change', apply);
  window.addEventListener('storage', event => { if (event.key === 'octipus-theme' || event.key === 'octipus-design' || event.key === null) apply(); });
  window.addEventListener('octipus-theme-change', apply);
  apply();
})();
