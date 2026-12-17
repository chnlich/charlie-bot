// The page's own checks on the words it sends and the words it accepts as a yes. They run in the page, not in the
// model, so a model that proposes an approval word or a yes it did not hear is still stopped here.

// The form a word is compared in: lower case, with spaces and punctuation removed.
function talkNormalize(text) {
  return String(text).toLowerCase().replace(/[\s\p{P}\p{S}]+/gu, '');
}

// Whether `text` contains one of the approval words, after both are normalized.
function talkContainsApprovalWord(text, approvalWords) {
  const normalized = talkNormalize(text);
  return approvalWords.some((word) => normalized.includes(talkNormalize(word)));
}

// Whether an utterance is exactly one of the words, after normalizing. A longer phrase that contains a yes word is not a yes.
function talkIsWord(text, words) {
  const normalized = talkNormalize(text);
  return words.some((word) => normalized === talkNormalize(word));
}
