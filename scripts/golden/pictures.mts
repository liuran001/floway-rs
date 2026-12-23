// Generates crates/libs/images/tests/pictures.generated.json: images of every
// kind that is read, the size that the Node target reads from them, and what sharp makes
// of them.
//
//   FLOWAY_TS_DIR=$PWD/.tools/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/pictures.mts [directory of further .avif files]
//
// Those in the repository are from libavif's tests/data (BSD-2-Clause):
// color_grid_alpha_nogrid.avif, sofa_grid1x5_420.avif, clop_irot_imor.avif.

import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { gzipSync } from 'node:zlib';

import { repoRoot, ts } from './translate/setup.mts';

const sharp = createRequire(join(process.env.FLOWAY_TS_DIR!, 'platforms/node/package.json'))('sharp');
const { dimensionsFromBytes } = await ts('platform/src/image-processor.ts');

const WIDTH = 97;
const HEIGHT = 61;
const raw = (channels: 3 | 4, color: (x: number, y: number) => number[]) => {
  const pixels = Buffer.alloc(WIDTH * HEIGHT * channels);
  for (let at = 0; at < WIDTH * HEIGHT; at++) color(at % WIDTH, Math.floor(at / WIDTH)).slice(0, channels).forEach((value, channel) => { pixels[at * channels + channel] = value; });
  return sharp(pixels, { raw: { width: WIDTH, height: HEIGHT, channels } });
};
const slope = (x: number, y: number) => [x * 255 / WIDTH, y * 255 / HEIGHT, 255 - x * 2, 255 - y * 4];
const areas = (x: number, y: number) => x > 40 && y > 20 ? [220, 30, 40, 255] : x < 20 ? [10, 200, 90, 128] : [250, 250, 250, 0];

const pictures: Record<string, Buffer> = {};
for (const channels of [3, 4] as const) for (const [name, color] of Object.entries({ slope, areas })) {
  for (const chromaSubsampling of ['4:2:0', '4:4:4']) for (const bitdepth of [8, 10, 12]) {
    pictures[`${name} of ${channels} channels, ${chromaSubsampling}, ${bitdepth} bits.avif`] = await raw(channels, color).avif({ chromaSubsampling, bitdepth, quality: 80 }).toBuffer();
  }
  pictures[`${name} of ${channels} channels, lossless.avif`] = await raw(channels, color).avif({ lossless: true }).toBuffer();
}
pictures['gray.avif'] = await raw(3, slope).grayscale().avif({ quality: 80 }).toBuffer();
pictures['of a wide gamut.avif'] = await raw(3, slope).withIccProfile('p3').avif({ quality: 90 }).toBuffer();
for (const channels of [3, 4] as const) {
  for (const compression of ['jpeg', 'lzw', 'deflate', 'packbits', 'none'] as const) pictures[`${compression} of ${channels} channels.tiff`] = await raw(channels, slope).tiff({ compression, quality: 90 }).toBuffer();
  pictures[`deflate of ${channels} channels, 16 bits.tiff`] = await raw(channels, slope).toColourspace('rgb16').tiff({ compression: 'deflate' }).toBuffer();
  pictures[`of ${channels} channels, 16 bits.png`] = await raw(channels, slope).toColourspace('rgb16').png().toBuffer();
  pictures[`of ${channels} channels and few colors.png`] = await raw(channels, areas).png({ palette: true }).toBuffer();
  pictures[`of ${channels} channels.gif`] = await raw(channels, areas).gif().toBuffer();
  pictures[`of ${channels} channels.webp`] = await raw(channels, slope).webp({ quality: 90 }).toBuffer();
}
pictures['jpeg in tiles.tiff'] = await raw(3, slope).tiff({ compression: 'jpeg', quality: 90, tile: true, tileWidth: 48, tileHeight: 32 }).toBuffer();
pictures['jpeg without subsampling.tiff'] = await raw(3, slope).tiff({ compression: 'jpeg', quality: 95 }).toBuffer();
pictures['jpeg of a wide gamut.tiff'] = await raw(3, slope).withIccProfile('p3').tiff({ compression: 'jpeg', quality: 95 }).toBuffer();
pictures['jpeg in gray.tiff'] = await raw(3, slope).grayscale().tiff({ compression: 'jpeg', quality: 90 }).toBuffer();
pictures['in gray.tiff'] = await raw(3, slope).grayscale().tiff({ compression: 'lzw' }).toBuffer();
pictures['in four inks.tiff'] = await raw(3, slope).toColourspace('cmyk').tiff({ compression: 'lzw' }).toBuffer();
pictures['of a facsimile.tiff'] = await raw(3, areas).toColourspace('b-w').threshold().tiff({ compression: 'ccittfax4', bitdepth: 1 }).toBuffer();
pictures['plain.jpeg'] = await raw(3, slope).jpeg({ quality: 90 }).toBuffer();
pictures['progressive.jpeg'] = await raw(3, slope).jpeg({ quality: 90, progressive: true, chromaSubsampling: '4:4:4' }).toBuffer();
pictures['in gray.jpeg'] = await raw(3, slope).grayscale().jpeg({ quality: 90 }).toBuffer();
pictures['in four inks.jpeg'] = await raw(3, slope).toColourspace('cmyk').jpeg({ quality: 90 }).toBuffer();
pictures['of a wide gamut.jpeg'] = await raw(3, slope).withIccProfile('p3').jpeg({ quality: 95 }).toBuffer();
const [, , directory] = process.argv;
if (directory !== undefined) for (const name of readdirSync(directory).filter(name => name.endsWith('.avif'))) pictures[name] = readFileSync(join(directory, name));

const NAMESPACE = 'xmlns="http://www.w3.org/2000/svg"';
const SHAPES = '<rect width="60" height="30" fill="#c22"/><circle cx="50" cy="30" r="20" fill="blue" fill-opacity=".5"/><path d="M5 5L80 50" stroke="#0a0" stroke-width="3"/>';
const png = (await raw(4, areas).png().toBuffer()).toString('base64');
const svg = (attributes: string, content = SHAPES) => `<svg ${NAMESPACE} ${attributes}>${content}</svg>`;
const drawings: Record<string, string> = {
  'plain': svg('width="100" height="60"'),
  'of a view box': svg('viewBox="0 0 100 60"'),
  'of a view box elsewhere': svg('viewBox="-10,-10 120 80"'),
  'wide in a square': svg('width="100" height="100" viewBox="0 0 100 60"'),
  'of a width': svg('width="200" viewBox="0 0 100 60"'),
  'of a height': svg('height="30" viewBox="0 0 100 60"'),
  'of all there is': svg('width="100%" height=\'100%\' viewBox="0 0 100 60"'),
  'of half there is': svg('width="50%" height="50%" viewBox="0 0 100 60"'),
  'of no size': svg(''),
  'of no height': svg('width="90"'),
  'in centimeters': svg('width="5cm" height="3cm" viewBox="0 0 100 60"'),
  'in points': svg('width="100pt" height="60pt" viewBox="0 0 100 60"'),
  'of fractions': svg('width="100.6" height="60.4" viewBox="0 0 100 60"'),
  'of an exponent': svg('width="1e2" height="6e1"'),
  'with a prolog': `<?xml version="1.0" encoding="UTF-8"?>\n<!-- hi -->\n<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">\n${svg('width=\'100px\' height=\'60px\'')}`,
  'with a long tag': svg(`data-x="${'x'.repeat(1200)}" width="100" height="60"`),
  'with paints': svg('width="100" height="60"', '<defs><linearGradient id="g"><stop stop-color="red"/><stop offset="1" stop-color="blue"/></linearGradient><filter id="b"><feGaussianBlur stdDeviation="3"/></filter><clipPath id="c"><circle cx="30" cy="30" r="25"/></clipPath><mask id="m"><rect width="100" height="60" fill="url(#g)"/></mask></defs><rect width="100" height="60" fill="url(#g)" clip-path="url(#c)"/><rect x="50" y="10" width="40" height="30" filter="url(#b)"/><rect x="0" y="45" width="100" height="10" mask="url(#m)"/>'),
  'with styles': svg('width="100" height="60"', '<style>.a{fill:#0c8;stroke:#222;stroke-width:4}#b{opacity:.4}</style><rect class="a" x="10" y="10" width="50" height="30"/><g id="b" transform="rotate(20 60 40)"><ellipse cx="60" cy="40" rx="30" ry="10"/></g>'),
  'with symbols': svg('width="100" height="60"', '<symbol id="s" viewBox="0 0 10 10"><rect width="10" height="10" fill="teal"/></symbol><use href="#s" x="10" y="10" width="30" height="30"/><use href="#s" x="50" y="20" width="20" height="40"/>'),
  'with an image': svg('width="97" height="61"', `<image width="97" height="61" href="data:image/png;base64,${png}"/>`),
  'with images elsewhere': svg('width="100" height="60"', `${SHAPES}<image width="97" height="61" href="file:///etc/x.png"/><image width="97" height="61" href="https://img.example/x.png"/>`),
  'with nothing': svg('width="100" height="60"', ''),
  'with an entity': `<!DOCTYPE svg [<!ENTITY c "#c22">]>${svg('width="100" height="60"', '<rect width="50" height="50" fill="&c;"/>')}`,
  'that does not end': `<svg ${NAMESPACE} width="100" height="60">${SHAPES}`,
  'of size zero': svg('width="0" height="0"'),
  'without a namespace': `<svg width="100" height="60">${SHAPES}</svg>`,
};
for (const [name, text] of Object.entries(drawings)) pictures[`${name}.svg`] = Buffer.from(text);
pictures['compressed.svgz'] = gzipSync(drawings.plain!);

const COLUMNS = 6;
const ROWS = 4;
/** The mean color of each part of an image, as it looks on black. */
const parts = async (image: Buffer) => {
  const { data, info } = await sharp(image).ensureAlpha().raw().toBuffer({ resolveWithObject: true });
  const sums = Array.from({ length: COLUMNS * ROWS }, () => [0, 0, 0, 0, 0]);
  for (let y = 0; y < info.height; y++) for (let x = 0; x < info.width; x++) {
    const sum = sums[Math.floor(y * ROWS / info.height) * COLUMNS + Math.floor(x * COLUMNS / info.width)]!;
    const [red, green, blue, alpha] = data.subarray((y * info.width + x) * 4);
    [red * alpha / 255, green * alpha / 255, blue * alpha / 255, alpha, 1].forEach((value, at) => { sum[at] += value; });
  }
  return { size: [info.width, info.height], parts: sums.map(([red, green, blue, alpha, count]) => [red, green, blue, alpha].map(value => Math.round(value! / count!))) };
};
const converted = async (input: Buffer, target: number | null) => {
  try {
    let pipeline = sharp(input);
    if (target !== null) pipeline = pipeline.resize({ width: target, height: target, fit: 'inside', withoutEnlargement: true });
    return await parts(await pipeline.webp({ quality: 82 }).toBuffer());
  } catch {
    return null;
  }
};
const cases = [];
for (const [name, input] of Object.entries(pictures)) {
  const size = dimensionsFromBytes(input);
  // Without a size there is no target.
  cases.push({ name, input: input.toString('base64'), size: size && [size.width, size.height], original: await converted(input, null), ...size && { small: await converted(input, 40) } });
}
writeFileSync(join(repoRoot, 'crates/libs/images/tests/pictures.generated.json'), `[\n${cases.map(made => JSON.stringify(made)).join(',\n')}\n]\n`);
console.log(`${cases.length} pictures, ${cases.filter(made => made.original === null).length} refused`);
