// metro 0.82-0.84 does `const getImageSize = require('image-size'); getImageSize(input)`, where
// input is a Buffer or a file path (the 1.x way: it read the file itself). image-size 2.x exports
// `{imageSize}` and takes a buffer only; this gives metro what it expects.
const fs = require('fs');
const {imageSize} = require('image-size-v2');

module.exports = function getImageSize(input) {
  return imageSize(typeof input === 'string' ? fs.readFileSync(input) : input);
};
