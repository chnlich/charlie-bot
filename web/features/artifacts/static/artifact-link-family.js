// The artifact pages' family of file links. It loads with the file-link module, before any message is marked: the
// card module loads later, and a link probed in between costs a HEAD of the page that nothing reads.
var HTML_ARTIFACT_LINK_RE = /(^|\/)artifacts\/[^/]+\.html$/;

// Artifact pages are a family of file links. A served artifacts/*.html link is answered by the
// fetch that builds its card. Every artifact-page link keeps its /artifacts/<file> tail however
// its prefix was composed. A same-host URL carrying an /artifacts/ segment that the file-server
// prefix does not resolve is probed all the same. Same-host application routes (/diff,
// /perfetto) carry no such segment.
Chat.registerFileLinkFamily({
  name: 'artifact-pages',
  textSource: 'https?:\\/\\/[^\\s]+?\\/artifacts\\/' + Chat.FILE_LINK_TAIL_SOURCE,
  answersFor: function(pathname) { return HTML_ARTIFACT_LINK_RE.test(pathname); },
  recognizes: function(url) { return (url.pathname || '').indexOf('/artifacts/') !== -1; },
});
