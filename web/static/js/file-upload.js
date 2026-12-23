// ---------------------------------------------------------------------------
// File upload
// ---------------------------------------------------------------------------
let uploadedFiles = []; // Array of {id, filename, path, size, status, error}
let uploadsInFlight = 0;
let nextUploadId = 1;

// The chip statuses: every value `file.status` takes. The upload path writes
// one of these, and each chip site reads a status by its name here.
const FILE_STATUS = {
  UPLOADING: 'uploading',
  FAILED: 'failed',
  UPLOADED: 'uploaded',
};

// The send button's lock is a count, not a flag. Attachment uploads count in
// uploadsInFlight. A package that fills the input asynchronously opens an
// input-work window through inputWorkStarted and closes it through
// inputWorkSettled. Both carry the message the gate shows while the window is
// open. refreshSendLock below is the button's only disabled writer.
const inputWorkInFlight = new Map(); // waiting message -> open windows

const UPLOAD_IN_FLIGHT_MESSAGE = 'Please wait for the attachment upload to finish';

function inputWorkStarted(message) {
  inputWorkInFlight.set(message, (inputWorkInFlight.get(message) || 0) + 1);
  refreshSendLock();
}

function inputWorkSettled(message) {
  const open = inputWorkInFlight.get(message) - 1;
  if (open > 0) inputWorkInFlight.set(message, open);
  else inputWorkInFlight.delete(message);
  refreshSendLock();
}

// The chat-input and /compact send paths both refuse submission through this
// gate. The gate refuses while an attachment upload or an input-work window is
// open. One definition keeps the refusal behavior from drifting.
function blockIfUploadsInFlight() {
  if (uploadsInFlight <= 0 && !inputWorkInFlight.size) return false;
  showToast(uploadsInFlight > 0 ? UPLOAD_IN_FLIGHT_MESSAGE : inputWorkInFlight.keys().next().value, true);
  return true;
}

function getUploadedFileById(id) {
  return uploadedFiles.find((file) => file.id === id) || null;
}

function getUploadedFilesForPayload() {
  return uploadedFiles.filter((file) => file.status === FILE_STATUS.UPLOADED);
}

// The chat-message send path posts entries validated against UploadedFileRef
// in rust/crates/runtime/tasks/src/routes.rs; this projection is the wire payload's one definition.
function toPayloadFiles(files) {
  return files.map((file) => ({
    filename: file.filename,
    path: file.path,
    size: file.size,
  }));
}

function clearSentUploadedFiles(ids) {
  if (!Array.isArray(ids) || !ids.length) return;
  const sentIds = new Set(ids);
  uploadedFiles = uploadedFiles.filter((file) => !sentIds.has(file.id));
  renderFileChips();
}

// One chip's icon. A status outside the three known ones is a programming error, so the last arm
// throws instead of painting a success mark.
function renderFileChipIcon(file) {
  switch (file.status) {
    case FILE_STATUS.UPLOADING:
      return `<span class="file-chip-icon" aria-hidden="true">${cbIcon('loading', 14, 'file-chip-icon--spinner')}</span>`;
    case FILE_STATUS.FAILED:
      return `<span class="file-chip-icon" aria-hidden="true">${cbIcon('warning', 12)}</span>`;
    case FILE_STATUS.UPLOADED:
      return `<span class="file-chip-icon" aria-hidden="true">${cbIcon('done', 12)}</span>`;
    default:
      throw new Error('Unknown file status: ' + file.status);
  }
}

// One chip's remove button: an in-flight upload has none, and a failed or uploaded file can be removed.
function renderFileChipRemoveButton(file) {
  switch (file.status) {
    case FILE_STATUS.UPLOADING:
      return '';
    case FILE_STATUS.FAILED:
    case FILE_STATUS.UPLOADED:
      return `<button onclick="removeFile(${file.id})" title="Remove">${cbIcon('close', 12)}</button>`;
    default:
      throw new Error('Unknown file status: ' + file.status);
  }
}

// One chip's state label: only a failed upload carries one.
function renderFileChipStatusLabel(file) {
  switch (file.status) {
    case FILE_STATUS.UPLOADING:
    case FILE_STATUS.UPLOADED:
      return '';
    case FILE_STATUS.FAILED:
      return '<span class="file-chip-state">Failed</span>';
    default:
      throw new Error('Unknown file status: ' + file.status);
  }
}

async function handleFiles(input) {
  const files = Array.from(input.files);
  input.value = ''; // Reset so the same file can be re-selected
  uploadFiles(files);
}

// The loader (templates/js/file-upload.js) calls this with the files picked before this module landed.
function uploadFiles(files) {
  for (const file of files) {
    uploadFile(file);
  }
}

async function uploadFile(file) {
  const target = composerTargetSession();
  if (!target.id) return;
  const item = {
    id: nextUploadId++,
    filename: file.name,
    path: '',
    size: file.size,
    status: FILE_STATUS.UPLOADING,
    error: '',
  };
  uploadedFiles.push(item);
  renderFileChips();
  setUploadingState(true);
  // The attachment belongs to the session the page displays at press. A
  // switch that has not landed holds the upload. A click that moves on drops
  // it with its chip and a note.
  return bindComposerAction(target.id, 'interrupt',
      () => uploadFileToSession(target.id, file, item),
      () => {
        uploadedFiles = uploadedFiles.filter((chip) => chip.id !== item.id);
        renderFileChips();
        setUploadingState(false);
        showToast('Attachment dropped: the view moved on before the session loaded', true);
      });
}

async function uploadFileToSession(sessionId, file, item) {
  const form = new FormData();
  form.append('file', file);
  try {
    const res = await fetch(`/api/chat/${sessionId}/upload`, {method: 'POST', body: form});
    if (!res.ok) {
      const err = await res.json().catch(() => ({}));
      const errorText = String(err.detail || res.status);
      const chip = getUploadedFileById(item.id);
      if (chip && sessionId === SESSION_ID) {
        chip.status = FILE_STATUS.FAILED;
        chip.error = errorText;
        renderFileChips();
      }
      showToast('Upload failed: ' + errorText, true);
      return;
    }

    const data = await res.json();
    const chip = getUploadedFileById(item.id);
    if (!chip || sessionId !== SESSION_ID) return;
    chip.filename = data.filename;
    chip.path = data.path;
    chip.size = data.size;
    chip.status = FILE_STATUS.UPLOADED;
    chip.error = '';
    renderFileChips();
  } catch (err) {
    console.error('Upload failed:', err);
    const chip = getUploadedFileById(item.id);
    if (chip && sessionId === SESSION_ID) {
      chip.status = FILE_STATUS.FAILED;
      chip.error = err.message;
      renderFileChips();
    }
    showToast('Upload failed: ' + err.message, true);
  } finally {
    setUploadingState(false);
  }
}

function renderFileChips() {
  const container = document.getElementById('file-chips');
  if (!container) return;
  if (!uploadedFiles.length) {
    container.classList.add('hidden');
    container.innerHTML = '';
    return;
  }

  container.classList.remove('hidden');
  container.innerHTML = uploadedFiles.map((file) => {
    const title = escapeHtml(file.error || file.path || file.filename);
    const removeButton = renderFileChipRemoveButton(file);
    const statusLabel = renderFileChipStatusLabel(file);
    return `<span class="file-chip file-chip--${file.status}" title="${title}">`
      + renderFileChipIcon(file)
      + `<span class="file-chip-name">${escapeHtml(file.filename)}</span>`
      + statusLabel
      + removeButton
      + '</span>';
  }).join('');
}

function removeFile(id) {
  uploadedFiles = uploadedFiles.filter((file) => file.id !== id);
  renderFileChips();
}

// The send button's single disabled writer: locked exactly while an attachment
// upload or an input-work window is open, painted with the same greyed
// style the upload path always used. Thinking state never writes here, so a
// master run can neither lock nor unlock the button.
function refreshSendLock() {
  const btn = document.getElementById('send-btn');
  if (!btn) return;
  if (uploadsInFlight > 0 || inputWorkInFlight.size) {
    btn.setAttribute('disabled', '');
    btn.classList.add('opacity-50', 'cursor-not-allowed');
    btn.classList.remove('hover:bg-blue-500');
    return;
  }
  btn.removeAttribute('disabled');
  btn.classList.remove('opacity-50', 'cursor-not-allowed');
  btn.classList.add('hover:bg-blue-500');
}

// The attachment count's one adjuster: `busy` mirrors the upload window the
// caller just opened or closed, and the count drives the lock write.
function setUploadingState(busy) {
  uploadsInFlight += busy ? 1 : -1;
  refreshSendLock();
}

// ---------------------------------------------------------------------------
// Paste-screenshot support
// ---------------------------------------------------------------------------
const MIME_EXTENSION_MAP = {
  'image/png': 'png',
  'image/jpeg': 'jpg',
  'image/jpg': 'jpg',
  'image/gif': 'gif',
  'image/webp': 'webp',
  'image/bmp': 'bmp',
  'image/svg+xml': 'svg',
  'image/tiff': 'tiff',
  'image/heic': 'heic',
  'image/heif': 'heif',
};

function extensionForMime(mime) {
  return MIME_EXTENSION_MAP[(mime || '').toLowerCase()] || 'png';
}

function screenshotTimestamp(date) {
  const pad = (n) => String(n).padStart(2, '0');
  return (
    String(date.getFullYear())
    + pad(date.getMonth() + 1)
    + pad(date.getDate())
    + '-'
    + pad(date.getHours())
    + pad(date.getMinutes())
    + pad(date.getSeconds())
  );
}

function handlePaste(event) {
  const data = event.clipboardData;
  if (!data || !data.items) return;
  const imageBlobs = [];
  for (const item of data.items) {
    if (item.kind === 'file' && item.type && item.type.startsWith('image/')) {
      const blob = item.getAsFile();
      if (blob) imageBlobs.push(blob);
    }
  }
  if (!imageBlobs.length) return;
  event.preventDefault();
  uploadPastedImages(imageBlobs);
}

// The upload route overwrites a file of the same name, and several pastes can fall in one second, so the suffix
// counts every image named under the current stamp.
let lastScreenshotStamp = '';
let screenshotsUnderStamp = 0;

// Names and uploads pasted images. The loader calls this with the images pasted before this module landed.
function uploadPastedImages(imageBlobs) {
  const stamp = screenshotTimestamp(new Date());
  if (stamp !== lastScreenshotStamp) {
    lastScreenshotStamp = stamp;
    screenshotsUnderStamp = 0;
  }
  imageBlobs.forEach((blob) => {
    const ext = extensionForMime(blob.type);
    screenshotsUnderStamp += 1;
    const suffix = imageBlobs.length > 1 || screenshotsUnderStamp > 1 ? `-${screenshotsUnderStamp}` : '';
    const name = `screenshot-${stamp}${suffix}.${ext}`;
    const renamed = new File([blob], name, {type: blob.type});
    uploadFile(renamed);
  });
}

function initPasteUpload() {
  const input = document.getElementById('msg-input');
  if (!input) return;
  input.addEventListener('paste', handlePaste);
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initPasteUpload);
} else {
  initPasteUpload();
}
