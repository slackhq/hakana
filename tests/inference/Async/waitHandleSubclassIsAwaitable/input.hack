function sleep_fn(): (function(int): Awaitable<void>) {
    return HH\SleepWaitHandle::create<>;
}

function sleep_lambda(): (function(num): Awaitable<void>) {
    return async (num $delay_ms) ==> await HH\SleepWaitHandle::create((int)$delay_ms);
}

function sleep_direct(int $micros): Awaitable<void> {
    return HH\SleepWaitHandle::create($micros);
}

async function condition(HH\ConditionWaitHandle<int> $handle): Awaitable<int> {
    $value = await $handle;
    return $value;
}

function bad_condition(HH\ConditionWaitHandle<int> $handle): Awaitable<string> {
    return $handle;
}
