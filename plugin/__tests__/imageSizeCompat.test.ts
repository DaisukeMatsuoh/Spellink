// metro calls `require('image-size')` as a function, with a Buffer or a file path. The package that
// answers to that name is a small adapter over image-size 2.x (tools/image-size-compat), because
// the 1.x line has unfixed denial-of-service advisories. If this fails, `npm run build` fails too.
import fs from 'fs';
import os from 'os';
import path from 'path';

// A 3 x 2 pixel PNG.
const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAYAAACddGYaAAAAFUlEQVR4nGP8z8Dwn4GBgYGJAQoAHxcCAr7yTEsAAAAASUVORK5CYII=',
  'base64',
);

describe('image-size as metro uses it', () => {
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const getImageSize = require('image-size');

  it('answers the size of a buffer', () => {
    expect(getImageSize(PNG)).toMatchObject({width: 3, height: 2});
  });

  it('answers the size of a file named by its path', () => {
    const file = path.join(
      fs.mkdtempSync(path.join(os.tmpdir(), 'is-')),
      'a.png',
    );
    fs.writeFileSync(file, PNG);
    expect(getImageSize(file)).toMatchObject({width: 3, height: 2});
  });

  it('refuses what is not an image', () => {
    expect(() => getImageSize(Buffer.from('not an image at all'))).toThrow();
  });
});
