import TL
import TN
open TL
example : True := by
  tl_heartbeats tl_repeat 40 skip
  trivial
