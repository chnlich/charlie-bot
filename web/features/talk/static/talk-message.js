// The text the page sends to the chief: the read-back words, then the two sentences the page adds. The first sentence
// marks the message as a voice message that gives no take off and no approval. The second names the session whose
// reply was read last, and is left out when no reply has been read. `table` is the server's table for the language.
function composeChiefMessage(readback, lastReadName, table) {
  const lines = [readback, table.sentences.voice];
  if (lastReadName) lines.push(table.sentences.reply.replace('{name}', lastReadName));
  return lines.join('\n');
}

// The read-back words of a composed message: the text before the voice sentence. The approval check runs on these,
// since the added sentences may name a take off and say that the message gives no approval.
function talkReadbackOf(content, table) {
  const marker = `\n${table.sentences.voice}`;
  const at = content.indexOf(marker);
  return at < 0 ? content : content.slice(0, at);
}
