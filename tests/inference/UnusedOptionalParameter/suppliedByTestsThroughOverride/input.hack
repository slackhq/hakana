interface Store {
	public function fetch(int $id, bool $exclude_deleted = true): string;
}

final class DbStore implements Store {
	<<__Override>>
	public function fetch(int $id, bool $exclude_deleted = true): string {
		return $exclude_deleted ? (string)$id : '';
	}
}

function production(Store $store): string {
	return $store->fetch(1);
}
