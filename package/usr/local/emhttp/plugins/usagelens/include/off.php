<?php
/* Why and since when Usage Lens is off by its own decision: [text, time], or null if it did not. */
function usagelens_off(): ?array
{
    $file = '/boot/config/plugins/usagelens/off-switch.txt';
    $text = is_file($file) ? (string)file_get_contents($file, false, null, 0, 26) : '';
    if (!preg_match('/^Usage Lens off switch: ([1-4])\n$/D', $text, $match)) {
        return null;
    }
    if ($match[1] === '4') {
        // Also there while it is measuring right now.
        $pid = (int)@file_get_contents('/var/run/usagelens/usagelens.pid', false, null, 0, 12);
        if ($pid > 0 && @file_get_contents("/proc/$pid/comm") === "usagelensd\n") {
            return null;
        }
        return ['Usage Lens stays off because the server went down, or Usage Lens itself ended, while it was measuring. If that was a power cut, it is safe to start it again.', (int)filemtime($file)];
    }
    $what = ['1' => 'Docker did not answer', '2' => 'it did not respond itself', '3' => 'the server was too busy to let it run'];
    return ['Usage Lens switched itself off because ' . $what[$match[1]] . ' for 90 seconds.', (int)filemtime($file)];
}
