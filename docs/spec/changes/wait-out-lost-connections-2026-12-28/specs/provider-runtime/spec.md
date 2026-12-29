## ADDED Requirements

### Requirement: A lost connection can be waited out

A host SHALL be able to set how long a request may wait for an unreachable
endpoint. Once ordinary attempts are used up, the runtime SHALL keep retrying a
request that failed before the endpoint answered, until the configured time has
passed since the request's first such failure. The delay between those tries SHALL
double from the retry policy's cap up to one minute.
The wait MUST end at once on cancellation and MUST NOT outlast the turn's deadline
or a first-response limit. An error the endpoint returned, and a failure after the
response produced output, MUST NOT use this wait. Each retry SHALL be reported like
any other. The default SHALL be no wait.

#### Scenario: The network comes back

- **GIVEN** a ten-minute wait and three attempts
- **WHEN** the endpoint is unreachable for five minutes and then answers
- **THEN** the turn continues with that answer

#### Scenario: The network stays down

- **WHEN** the endpoint is unreachable for longer than the configured wait
- **THEN** the turn fails with the connection error, as it does today

#### Scenario: The user stops it

- **WHEN** the turn is interrupted during the wait
- **THEN** it ends at once as interrupted

#### Scenario: The endpoint answers with an error

- **WHEN** the endpoint returns a server error on every attempt
- **THEN** only the ordinary attempts are used

#### Scenario: Another failure during the outage

- **GIVEN** a request already waiting for the network
- **WHEN** an attempt reaches the endpoint and gets a server error
- **THEN** that error is judged by the ordinary attempts, which are used up
