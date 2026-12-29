// Runs before the page is drawn, so the right theme shows at once. The demo reads the same setting.
const system = matchMedia('(prefers-color-scheme: dark)');
function useTheme() {
  const t = localStorage.getItem('theme') || 'system';
  document.documentElement.dataset.theme = t === 'system' ? (system.matches ? 'dark' : 'light') : t;
  for (const b of document.querySelectorAll('[data-theme-set]')) b.setAttribute('aria-pressed', b.dataset.themeSet === t);
}
useTheme();
document.documentElement.classList.add('js');
system.addEventListener('change', useTheme);
addEventListener('storage', useTheme);
document.addEventListener('DOMContentLoaded', () => {
  useTheme();
  const demo = document.querySelector('iframe');
  for (const b of document.querySelectorAll('[data-theme-set]')) b.addEventListener('click', () => { localStorage.setItem('theme', b.dataset.themeSet); useTheme(); });
  document.getElementById('damage')?.addEventListener('click', () => {
    demo.contentWindow.damage?.();
    demo.scrollIntoView({ block: 'center', behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth' });
  });
  for (const b of document.querySelectorAll('.copy')) b.addEventListener('click', async () => {
    try { await navigator.clipboard.writeText(b.previousElementSibling.textContent); b.textContent = 'Copied'; }
    catch { getSelection().selectAllChildren(b.previousElementSibling); b.textContent = 'Press Ctrl+C'; }
    setTimeout(() => { b.textContent = 'Copy'; }, 2000);
  });
  const watch = new IntersectionObserver(all => { for (const e of all) if (e.isIntersecting) { e.target.classList.add('seen'); watch.unobserve(e.target); } }, { threshold: 0.4 });
  for (const p of document.querySelectorAll('.proof')) watch.observe(p);
});
