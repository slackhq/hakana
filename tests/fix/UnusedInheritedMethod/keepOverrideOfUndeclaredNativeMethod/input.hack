final class FakeConnection extends \AsyncMysqlConnection {
	<<__Override>>
	public function wasFromPoolHit(): bool {
		return false;
	}
}

function was_pool_hit(\AsyncMysqlConnection $conn): bool {
	/* HAKANA_IGNORE[NonExistentMethod] */
	return $conn->wasFromPoolHit();
}

<<__EntryPoint>>
function main(): void {
	$conn = HH\Asio\join(\AsyncMysqlClient::connect('h', 1, 'd', 'u', 'p'));
	echo was_pool_hit($conn) ? 'y' : 'n';
	echo FakeConnection::class;
}
