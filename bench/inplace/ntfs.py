"""Run the private-volume experiment on an explicitly selected Windows volume."""
import os
import sys
from large import main

if __name__ == "__main__":
    if os.name != "nt":
        sys.exit("Requires Windows")
    main()
