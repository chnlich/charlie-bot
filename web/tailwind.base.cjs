// The Tailwind settings every stylesheet build under web/ shares: the dark-mode strategy, the theme extension and
// the plugin list. Each config spreads this object and sets only its own `content` globs.
module.exports = {
  darkMode: 'class',
  theme: { extend: { colors: { slate: { 850: '#172033' } } } },
  plugins: [],
};
