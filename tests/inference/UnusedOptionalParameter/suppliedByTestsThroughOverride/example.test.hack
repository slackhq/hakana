function test_fetch(): string {
	return (new DbStore())->fetch(1, false);
}
