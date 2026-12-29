// A classic plugin for the lab. It encodes to HEVC on the CPU, slowly for long.mkv as long as the library
// has no file .fast, and asks for an encoder that does not exist for broken.mkv.
const fs = require('fs');

const details = () => ({
  id: 'Tdarr_Plugin_lab1_Encode',
  Stage: 'Pre-processing',
  Name: 'Lab encode',
  Type: 'Video',
  Operation: 'Transcode',
  Description: 'Encode to HEVC on the CPU.',
  Version: '1.0',
  Tags: 'pre-processing,ffmpeg',
  Inputs: [],
});

const plugin = (file) => {
  const response = {
    processFile: false,
    preset: '',
    container: '.mkv',
    handBrakeMode: false,
    FFmpegMode: true,
    reQueueAfter: true,
    infoLog: '',
  };
  if (file.ffProbeData.streams[0].codec_name === 'hevc') {
    response.infoLog += 'Already HEVC.\n';
    return response;
  }
  let encoder = 'libx265 -preset ultrafast -x265-params log-level=error';
  if (file._id.includes('broken')) encoder = 'lab_missing_encoder';
  if (file._id.includes('long') && !fs.existsSync('/media/tdarr/.fast')) encoder = 'libx265 -preset slower -x265-params log-level=error';
  response.processFile = true;
  response.preset = `, -map 0:v -c:v ${encoder}`;
  response.infoLog += 'Encoding.\n';
  return response;
};

module.exports.details = details;
module.exports.plugin = plugin;
