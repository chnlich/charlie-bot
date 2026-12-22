// The frames of the live voice socket. The page sends microphone audio, the results of the model's calls and the close,
// and reads the server's events back as the small set of events the page acts on. The token is in the socket's URL
// only; the key never reaches the page.

function talkConnectFrame(interactionId) {
  return JSON.stringify({event_type: 'interaction.connect', id: interactionId});
}

// One chunk of microphone audio: base64 of 16 kHz little-endian PCM16.
function talkAudioFrame(pcm16Base64) {
  return JSON.stringify({event_type: 'input.audio.append', data: pcm16Base64});
}

// The answer to one of the model's calls. The result is an object the model reads.
function talkResultFrame(call, result) {
  return JSON.stringify({
    event_type: 'function_result',
    call_id: call.callId,
    name: call.name,
    is_error: false,
    result,
  });
}

function talkCompleteFrame() {
  return JSON.stringify({event_type: 'interaction.complete'});
}

// Reads one server frame into the event the page acts on, or null for a frame the page does not use. The live socket
// sends binary messages, which the page takes as ArrayBuffers (binaryType 'arraybuffer'); a text message arrives as a
// string. One utterance arrives as a start naming its speaker ('user' or 'model'), any number of final deltas that each
// carry the next piece of its words, and a stop, all under one transcript id.
function talkParseFrame(raw) {
  const frame = JSON.parse(typeof raw === 'string' ? raw : new TextDecoder().decode(raw));
  switch (frame.event_type) {
    case 'interaction.connected':
      return {type: 'connected'};
    case 'output.audio.append':
      return {type: 'audio', data: frame.data};
    case 'output.transcript.start':
      return {type: 'transcriptStart', id: frame.transcript_id, source: frame.source};
    case 'output.transcript.delta':
      if (frame.transcription_type === 'interim') return null;
      return {type: 'transcriptDelta', id: frame.transcript_id, text: frame.text || ''};
    case 'output.transcript.stop':
      return {type: 'transcriptStop', id: frame.transcript_id};
    case 'function_call':
      return {type: 'call', name: frame.name, args: frame.arguments || {}, callId: frame.call_id};
    case 'output.interrupted':
      return {type: 'interrupted'};
    case 'interaction.status_update':
      return {type: 'status', status: frame.status};
    case 'interaction.requires_reconnection':
      return {type: 'reconnect'};
    case 'error':
      return {type: 'error', detail: frame.error};
    case 'interaction.completed':
      return {type: 'completed'};
    default:
      return null;
  }
}
