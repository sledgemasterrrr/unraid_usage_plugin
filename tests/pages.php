<?php
/* Runs the settings page and the bridge with stand-ins for what Unraid provides.
 * usage: php pages.php WEB_FOLDER EMPTY_FOLDER */
error_reporting(E_ALL);
set_error_handler(function (int $level, string $text, string $file, int $line) {
    if (!(error_reporting() & $level)) return true; // expected, marked with @
    throw new ErrorException($text, 0, $level, $file, $line);
});
[, $web, $dir] = $argv;
$body = preg_replace('/^.*?\n---\n/s', '', file_get_contents("$web/UsageLensSettings.page"), 1);
mkdir("$dir/include");
$files = ['page.php' => $body];
foreach (['off.php', 'api.php'] as $name) $files["include/$name"] = file_get_contents("$web/include/$name");
foreach ($files as $name => $source) {
    $places = ['/boot/config/plugins/usagelens', '/usr/local/emhttp/plugins/usagelens', '/var/run/usagelens'];
    file_put_contents("$dir/$name", str_replace($places, $dir, $source));
}

function parse_plugin_cfg(string $name): array
{
    return ['SERVICE' => 'enable', 'SCAN' => 'daily', 'EXCLUDE' => 'a"b'];
}
function mk_option($select, $value, $text): string
{
    return "<option value='$value'" . ($value == $select ? ' selected' : '') . ">$text</option>";
}
function page(string $dir): string
{
    clearstatcache();
    ob_start();
    include "$dir/page.php";
    return ob_get_clean();
}
function bridge(string $dir): array
{
    $code = '$_SERVER["REQUEST_METHOD"] = "GET"; $_GET = ["r" => "/status"]; include $argv[1];';
    $command = implode(' ', array_map('escapeshellarg', [PHP_BINARY, '-r', $code, '--', "$dir/include/api.php"]));
    return json_decode(shell_exec($command), true, 9, JSON_THROW_ON_ERROR);
}
function check(bool $ok, string $what): void
{
    if (!$ok) {
        echo "FAILED: $what\n";
        exit(1);
    }
}

$note = "$dir/off-switch.txt";
$line = 'Usage Lens off switch: ';
foreach ([null, "{$line}0\n", "{$line}5\n", "{$line}1", "{$line}1\nmore", '<script>'] as $text) {
    if ($text !== null) file_put_contents($note, $text);
    $html = page($dir);
    check(!str_contains($html, '<p><b>Usage Lens'), 'claims to be off: ' . json_encode($text));
    check(str_contains($html, "<option value='enable' selected>Yes"), 'does not show Yes');
    check(str_contains($html, 'name="#arg[2]" value=""'), 'passes a time without a shutdown');
    check(str_contains($html, 'value="a&quot;b"'), 'does not escape a setting');
    check(bridge($dir) === ['error' => 'the background service is not running.'], 'wrong answer while stopped');
}
$reasons = [
    '1' => 'switched itself off because Docker did not answer',
    '2' => 'switched itself off because it did not respond itself',
    '3' => 'switched itself off because the server was too busy',
    '4' => 'stays off because the server went down',
];
foreach ($reasons as $digit => $why) {
    file_put_contents($note, "$line$digit\n");
    touch($note, 1_790_000_000);
    $html = page($dir);
    check(str_contains($html, "\n\n<p><b>Usage Lens $why"), "does not say: $why");
    check(str_contains($html, "<option value='disable' selected>No"), 'does not show No');
    check(str_contains($html, 'name="#arg[1]" value="apply"'), 'does not apply');
    check(str_contains($html, 'name="#arg[2]" value="1790000000"'), 'does not pass the time');
    check(str_contains($html, "</p>\n\nRun Usage Lens:\n"), 'Unraid would not see the first setting');
    $answer = bridge($dir);
    check($answer['off'] === true && str_contains($answer['error'], $why), "the bridge does not say: $why");
}
// Answers that come late, in drops, or not at all must not keep a PHP process of Unraid busy.
foreach (['whole' => '{"now": 1}', 'silent' => '', 'drops' => 'x'] as $kind => $data) {
    $server = stream_socket_server("unix://$dir/usagelens.sock");
    $code = '$_SERVER["REQUEST_METHOD"] = "GET"; $_GET = ["r" => "/status"]; include $argv[1];';
    $began = microtime(true);
    $process = proc_open([PHP_BINARY, '-r', $code, '--', "$dir/include/api.php"], [1 => ['pipe', 'w']], $pipes);
    $client = stream_socket_accept($server, 10);
    check(fgets($client) === "GET /status?\n", 'wrong request');
    if ($kind === 'whole') {
        fwrite($client, substr($data, 0, 4));
        usleep(500_000);
        fwrite($client, substr($data, 4));
        fclose($client);
    }
    while ($kind === 'drops' && proc_get_status($process)['running'] && microtime(true) - $began < 12) {
        @fwrite($client, $data);
        usleep(200_000);
    }
    $answer = json_decode(stream_get_contents($pipes[1]), true);
    $took = microtime(true) - $began;
    proc_close($process);
    unlink("$dir/usagelens.sock");
    check($took < 6.5, "$kind: waited $took s");
    check($kind === 'whole' ? $answer === ['now' => 1] : str_contains($answer['error'], 'too long'), "$kind: wrong answer " . json_encode($answer));
}
// While it is measuring, the note says 4 as well.
copy('/bin/sleep', "$dir/usagelensd");
chmod("$dir/usagelensd", 0700);
$process = proc_open(["$dir/usagelensd", '60'], [], $pipes);
$pid = proc_get_status($process)['pid'];
for ($i = 0; $i < 50 && file_get_contents("/proc/$pid/comm") !== "usagelensd\n"; $i++) usleep(100_000);
file_put_contents("$dir/usagelens.pid", "$pid\n");
$html = page($dir);
proc_terminate($process);
proc_close($process);
check(!str_contains($html, '<p><b>Usage Lens') && str_contains($html, "<option value='enable' selected>Yes"), 'claims to be off while it is measuring');
check(str_contains(page($dir), 'stays off because'), 'an old process number hides a crash');
