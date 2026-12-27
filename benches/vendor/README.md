# Browser fixture dependencies

The fixture runs offline without Node. The two UMD production builds come
from the React and React DOM 18.3.1 npm distributions. The CSS file contains
only the utility rules used by the fixture, extracted from the prebuilt
Tailwind CSS 2.2.19 distribution. Each npm tarball was verified against its
published SHA-512 integrity digest. The corresponding licenses are included
in this directory.
