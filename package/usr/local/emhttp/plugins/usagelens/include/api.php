<?php
/* Passes a fixed list of requests to the local daemon. Unraid has already checked the login
 * (nginx) and, for POST, the CSRF token (auto-prepended). Nothing here writes or runs anything. */
header('Content-Type: application/json');
header('X-Content-Type-Options: nosniff');
header('Cache-Control: no-store');

const ROUTES = [
    'GET' => ['/status', '/summary', '/report', '/container', '/tree', '/files', '/docker'],
    'POST' => ['/scan', '/docker'],
];

function fail(string $message): never
{
    exit(json_encode(['error' => $message]));
}

$method = $_SERVER['REQUEST_METHOD'] ?? '';
$params = array_filter($_GET, 'is_string');
$route = $params['r'] ?? '';
unset($params['r']);
if (!in_array($route, ROUTES[$method] ?? [], true)) {
    http_response_code(400);
    fail('unknown request');
}
// http_build_query percent-encodes everything, so the request always stays on one line.
$line = "$method $route?" . http_build_query($params) . "\n";
if (strlen($line) > 8000) {
    fail('request too long');
}
$socket = @stream_socket_client('unix:///var/run/usagelens/usagelens.sock', $errno, $error, 2);
if ($socket === false) {
    require_once __DIR__ . '/off.php';
    $off = usagelens_off();
    exit(json_encode($off ? ['error' => $off[0], 'off' => true] : ['error' => 'the background service is not running.']));
}
stream_set_timeout($socket, 15);
fwrite($socket, $line);
$reply = stream_get_contents($socket);
fclose($socket);
echo $reply !== false && $reply !== '' ? $reply : json_encode(['error' => 'the background service did not answer.']);
