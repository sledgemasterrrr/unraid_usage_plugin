<?php
/* Why and when Usage Lens switched itself off: [text, time], or null if it did not. */
function usagelens_off(): ?array
{
    $file = '/boot/config/plugins/usagelens/off-switch.txt';
    $text = is_file($file) ? (string)file_get_contents($file, false, null, 0, 26) : '';
    if (!preg_match('/^Usage Lens off switch: ([1-9])\n$/D', $text, $match)) {
        return null;
    }
    $what = ['1' => 'Docker did not answer', '2' => 'it did not respond itself', '3' => 'the server was too busy to let it run'];
    return ['Usage Lens switched itself off because ' . ($what[$match[1]] ?? 'something hung') . ' for 90 seconds.', (int)filemtime($file)];
}
