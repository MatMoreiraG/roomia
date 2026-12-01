"""Register patrons for library workshops and issue confirmations."""

from threading import Lock


class Workshop:
    """Track the limited number of places for a workshop."""

    def __init__(self, seats):
        self.seats = seats
        self._guests = {}
        self._lock = Lock()

    def enroll(self, card, name):
        with self._lock:
            if card in self._guests:
                return True
            if len(self._guests) >= self.seats:
                return False
            self._guests[card] = name
            return True

    def guest_list(self):
        with self._lock:
            return tuple(sorted(self._guests.values()))


def patron_by_name(db, name):
    """Return the matching card and name from the local directory."""
    return db.execute(
        "SELECT card, name FROM patrons WHERE name = ?", (name,)
    ).fetchone()


def qualifies(age, minimum_age):
    """Determine eligibility using the workshop's inclusive minimum age."""
    return age >= minimum_age


def send_confirmation(mailer, address, title):
    """Send a confirmation. Delivery failures reach the calling job."""
    subject = f"Workshop confirmation: {title}"
    mailer.send(address, subject)
