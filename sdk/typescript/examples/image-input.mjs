// Image + text input on Streaming agent v3 (requires imageInput: true at open).
// Usage: MODEL=... OPENAI_BASE_URL=... OPENAI_API_KEY=... IMAGE_PATH=./photo.png node examples/image-input.mjs
import { readFileSync } from 'node:fs';
import { mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, extname } from 'node:path';
import { imageBlock, startAgentTurn } from '@4fu/uat-sdk';

const root = mkdtempSync(join(tmpdir(), 'uat-example-image-'));
const cwd = join(root, 'workspace');
mkdirSync(cwd);
const imagePath = process.env.IMAGE_PATH ?? 'photo.png';
const mimeByExt = { '.png': 'image/png', '.jpg': 'image/jpeg', '.jpeg': 'image/jpeg', '.gif': 'image/gif', '.webp': 'image/webp' };
const mimeType = mimeByExt[extname(imagePath).toLowerCase()] ?? 'image/png';

const result = await startAgentTurn({
  model: process.env.MODEL ?? 'gpt-4o',
  endpoint: process.env.OPENAI_BASE_URL ?? 'https://api.openai.com/v1',
  key: process.env.OPENAI_API_KEY ?? '',
  cwd,
  data: join(root, 'private-data'),
  imageInput: true,
  input: [
    { type: 'text', text: 'Inspect this image and describe any error messages shown.' },
    imageBlock(readFileSync(imagePath), mimeType),
  ],
  // No tools selected by default; omitting approve denies any tool approval request.
});

if (result.status === 'completed') console.log(result.text);
else console.error('image turn status:', result.status);
