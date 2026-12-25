// The Tailwind build of web/static/css/tailwind.css, the stylesheet the app page and the diff viewer both link.
//
// It carries every utility those two pages can paint: the app page's own markup and partials, the core scripts,
// each page package's page part templates and static modules the page loads on use, and the diff viewer's
// templates and scripts. A package file neither page renders is left out, even when another page of the same
// package uses it: the standalone pages' own templates build no sheet of this one.
const base = require('./tailwind.base.cjs');

module.exports = {
  ...base,
  content: [
    './templates/index.html',
    './templates/partials/**/*.html',
    './static/js/**/*.js',
    './features/artifacts/templates/artifacts/page_*.html',
    './features/artifacts/static/**/*.js',
    './features/chat_threads/templates/chat_threads/page_*.html',
    './features/chat_threads/templates/chat_threads/*.js',
    './features/chat_threads/static/**/*.js',
    './features/cron/templates/cron/page_*.html',
    './features/cron/static/**/*.js',
    './features/diag/templates/diag/page_*.html',
    './features/diag/templates/**/*.js',
    './features/diff_view/**/*.{html,js}',
    './features/code_server/templates/**/*.html',
    './features/drafts/templates/drafts/page_*.html',
    './features/drafts/static/**/*.js',
    './features/side_question/templates/side_question/page_*.html',
    './features/side_question/templates/side_question/*.js',
    './features/side_question/static/**/*.js',
    './features/terminal/templates/terminal/page_*.html',
    './features/terminal/static/**/*.js',
    './features/usage/templates/usage/page_*.html',
    './features/usage/static/**/*.js',
    './features/voice/templates/voice/page_*.html',
    './features/voice/templates/voice/voice-events.js',
    './features/voice/static/**/*.js',
    './backends/*/templates/**/*.html',
    './backends/*/static/**/*.js',
  ],
};
