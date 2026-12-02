import { describe, expect, it } from 'vitest'

import { containerHoldsReEncode, fitDestination } from './export'

describe('where a re-encoded export can be written', () => {
  it('keeps a destination that can hold the codec and AAC', () => {
    expect(fitDestination('C:/v/clip - snipped.mkv', true, 'av1')).toBe('C:/v/clip - snipped.mkv')
    expect(fitDestination('C:/v/clip - snipped.avi', true, 'h264')).toBe('C:/v/clip - snipped.avi')
  })

  it('moves a WebM, an MPEG or a GIF to an MP4 beside it', () => {
    expect(fitDestination('C:/v/clip - snipped.webm', true, 'h264')).toBe('C:/v/clip - snipped.mp4')
    expect(fitDestination('C:/v/a.b/clip.VOB', true, 'h264')).toBe('C:/v/a.b/clip.mp4')
    expect(fitDestination('C:/v/clip.gif', true, 'hevc')).toBe('C:/v/clip.mp4')
  })

  it('moves an AVI when the chosen codec cannot live in one', () => {
    expect(fitDestination('C:/v/clip.avi', true, 'hevc')).toBe('C:/v/clip.mp4')
  })

  it('leaves a copy alone, since it writes what the source already holds', () => {
    expect(fitDestination('C:/v/clip.webm', false, 'h264')).toBe('C:/v/clip.webm')
  })

  it('gives a name without an extension one', () => {
    expect(fitDestination('C:/v.d/clip', true, 'h264')).toBe('C:/v.d/clip.mp4')
    expect(fitDestination('', true, 'h264')).toBe('')
  })

  it('agrees with the backend on every case the backend tests', () => {
    expect(containerHoldsReEncode('MOV', 'av1')).toBe(true)
    expect(containerHoldsReEncode('ts', 'hevc')).toBe(true)
    expect(containerHoldsReEncode('m2ts', 'av1')).toBe(false)
    for (const extension of ['webm', 'ogv', 'ogg', 'mpg', 'vob', 'mxf', 'gif', 'wmv', 'asf', '']) {
      expect(containerHoldsReEncode(extension, 'h264')).toBe(false)
    }
  })
})
